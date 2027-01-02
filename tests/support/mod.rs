//! Shared helpers for the `ctx serve` tests: scratch trees and a server child process.

#![allow(dead_code)]

pub mod fake_embed;
pub mod fake_gcs;
pub mod fake_github;
pub mod fake_google;
pub mod fake_http;
pub mod fake_lane;
pub mod fake_matrix;
pub mod fake_tailscaled;
#[cfg(target_os = "linux")]
pub mod supervisor;
#[cfg(not(target_os = "linux"))]
#[path = "supervisor_portable.rs"]
pub mod supervisor;
pub use self::supervisor::ServerChild;
pub mod test_environment;
pub mod tls_fixture;
pub mod windows;

use std::io::{BufRead as _, BufReader, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

/// Google's signing keys as a test key set, and the private key that matches them.
pub const JWKS: &str = include_str!("../fixtures/jwks.json");
/// The private key that matches [`JWKS`], as PKCS#8.
pub const SIGNING_KEY: &str = include_str!("../fixtures/jwt-signing-key.pem");
/// The key id the fixture key set publishes.
pub const KEY_ID: &str = "ctx-test-key";
/// The issuer Google puts in an identity token.
pub const GOOGLE_ISSUER: &str = "https://accounts.google.com";

/// The label of the PEM frame a PKCS#1 RSA private key is written in.
const PKCS1_LABEL: &str = "RSA PRIVATE KEY";

/// The bytes a PKCS#8 RSA key holds between its two length bytes and the two length bytes of
/// the PKCS#1 key it wraps: version 0, the `rsaEncryption` algorithm with its NULL parameters,
/// and the tag of the OCTET STRING that holds the PKCS#1 key, with its two-byte length form.
const PKCS8_RSA_HEADER: [u8; 20] = [
    0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01,
    0x05, 0x00, 0x04, 0x82,
];

/// [`SIGNING_KEY`] as a PKCS#1 PEM, the form GitHub hands out an App's private key in.
///
/// It is made from the PKCS#8 fixture rather than kept as a file: a PKCS#8 RSA key is its
/// PKCS#1 key behind a fixed header, so the repository holds one test key, not two.
///
/// # Errors
///
/// Returns an error when the fixture is not base64, or not a PKCS#8 RSA key behind that header.
pub fn signing_key_pkcs1() -> Result<String> {
    let body: String = SIGNING_KEY
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let pkcs8 = STANDARD
        .decode(body)
        .context("decoding the fixture signing key")?;
    let (sequence, rest) = pkcs8
        .split_first_chunk::<4>()
        .context("the fixture signing key is too short")?;
    let (algorithm, rest) = rest
        .split_first_chunk::<20>()
        .context("the fixture signing key is too short")?;
    let (length, pkcs1) = rest
        .split_first_chunk::<2>()
        .context("the fixture signing key is too short")?;
    if !sequence.starts_with(&[0x30, 0x82])
        || *algorithm != PKCS8_RSA_HEADER
        || usize::from(u16::from_be_bytes(*length)) != pkcs1.len()
    {
        bail!("the fixture signing key is not a PKCS#8 RSA key behind the expected header");
    }
    let encoded = STANDARD.encode(pkcs1);
    let mut lines = vec![format!("-----BEGIN {PKCS1_LABEL}-----")];
    for chunk in encoded.as_bytes().chunks(64) {
        lines.push(std::str::from_utf8(chunk)?.to_owned());
    }
    lines.push(format!("-----END {PKCS1_LABEL}-----"));
    let mut pem = lines.join("\n");
    pem.push('\n');
    Ok(pem)
}

/// Mints an identity token shaped like Google's, signed with the fixture key.
pub fn google_token(audience: &str, email: &str) -> Result<String> {
    sign_token(audience, email, GOOGLE_ISSUER, KEY_ID)
}

/// Mints an identity token shaped like Google's for an account Google hosts for
/// `hosted_domain`, which Google names in the token's `hd` claim.
pub fn hosted_google_token(audience: &str, email: &str, hosted_domain: &str) -> Result<String> {
    sign_claims(
        audience,
        email,
        GOOGLE_ISSUER,
        KEY_ID,
        &[("hd", json!(hosted_domain))],
    )
}

/// Mints an identity token with every field a test may want to spoil.
pub fn sign_token(audience: &str, email: &str, issuer: &str, key_id: &str) -> Result<String> {
    sign_claims(audience, email, issuer, key_id, &[])
}

fn sign_claims(
    audience: &str,
    email: &str,
    issuer: &str,
    key_id: &str,
    extra: &[(&str, serde_json::Value)],
) -> Result<String> {
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(SIGNING_KEY.as_bytes())
        .context("reading the fixture signing key")?;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(key_id.to_owned());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("reading the clock")?
        .as_secs();
    let mut claims = json!({
        "iss": issuer,
        "aud": audience,
        "sub": "100000000000000000001",
        "email": email,
        "email_verified": true,
        "iat": now,
        "exp": now + 3600,
    });
    if let Some(fields) = claims.as_object_mut() {
        for (name, value) in extra {
            fields.insert((*name).to_owned(), value.clone());
        }
    }
    jsonwebtoken::encode(&header, &claims, &key).context("signing a test identity token")
}

/// Owns one test scratch directory until its caller returns or unwinds.
pub struct ScratchDir(PathBuf);

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for ScratchDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("removing scratch {}: {error}", self.0.display());
            }
        }
    }
}

/// Creates a fresh directory without replacing an existing path.
pub fn scratch(label: &str) -> Result<ScratchDir> {
    loop {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-{label}-{}-{suffix}",
            std::process::id()
        ));
        match std::fs::create_dir(&root) {
            Ok(()) => return Ok(ScratchDir(root)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", root.display()))
            }
        }
    }
}

/// A fixture tree which keeps its scratch root alive.
pub struct FixtureTree {
    root: ScratchDir,
    tree: PathBuf,
}

impl FixtureTree {
    pub fn new(root: ScratchDir) -> Self {
        let tree = root.join("tree");
        Self { root, tree }
    }
}

impl std::ops::Deref for FixtureTree {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.tree
    }
}

impl AsRef<Path> for FixtureTree {
    fn as_ref(&self) -> &Path {
        &self.tree
    }
}

impl AsRef<std::ffi::OsStr> for FixtureTree {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.tree.as_os_str()
    }
}

pub fn remove_scratch(path: &Path) -> Result<()> {
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

/// Writes `script` to `path` as an executable, from a child process.
///
/// Tests run on many threads, and a child another thread forks holds a copy of every file this
/// process has open until it execs. A program this process wrote itself could be held open for
/// writing by such a child when git or ctx runs it, which then fails with "Text file busy".
/// Only the short-lived `sh` below holds the file open, and it starts nothing else.
pub fn write_executable(path: &Path, script: &str) -> Result<()> {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting the writer of {}", path.display()))?;
    std::io::Write::write_all(
        &mut writer
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the writer has no standard input"))?,
        script.as_bytes(),
    )
    .with_context(|| format!("writing {}", path.display()))?;
    let status = writer.wait()?;
    if !status.success() {
        bail!("writing {} failed: {status}", path.display());
    }
    Ok(())
}

/// Waits until `path` exists, or fails after two minutes with `what`.
pub fn wait_for_path(path: &Path, what: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !path.exists() {
        if std::time::Instant::now() > deadline {
            bail!("{what} never happened");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

/// A small tree with one decision record, with its own state and data directories.
///
/// Each fixture keeps its own directories, so one test cannot see another's windows.
pub fn fixture_tree(label: &str) -> Result<FixtureTree> {
    let tree = FixtureTree::new(scratch(label)?);
    std::fs::create_dir_all(&tree)?;
    write_tree(&tree)?;
    Ok(tree)
}

/// An orphan-admission test must use paths outside this list, or the seed page hides the refusal.
pub const SEED_LINKS: &[&str] = &[
    "decisions/same.md",
    "decisions/a.md",
    "decisions/signed.md",
    "decisions/folder.md/inner.md",
    "decisions/tracked.md",
    " decisions/g.md",
    "\u{2003}decisions/g.md",
    "decisions/batch-parent.md",
    "decisions/good.md",
    "decisions/bad.md",
    "decisions/g.md",
    "decisions/h.md",
    "decisions/new.md",
    "decisions/b.md",
    "decisions/first.md",
    "decisions/second.md",
    "decisions/local.md",
    "decisions/alone.md",
    "decisions/stdin.md",
    "decisions/session.md",
    "decisions/private.md",
    "decisions/cadence.md",
    "decisions/cadence-two.md",
    "decisions/cadence-three.md",
    "decisions/left.md",
    "decisions/stored.md",
    "decisions/unpushed.md",
    "decisions/stale.md",
    "decisions/one.md",
    "decisions/two.md",
    "decisions/patience.md",
    "decisions/retried.md",
    "decisions/deferred.md",
    "decisions/late.md",
    "decisions/landed.md",
    "decisions/raced.md",
    "decisions/gone.md",
    "decisions/again.md",
    "decisions/later.md",
    "decisions/lost.md",
    "decisions/after.md",
    "decisions/contested.md",
    "decisions/other.md",
    "decisions/slow.md",
    "decisions/web.md",
    "decisions/absence.md",
    "decisions/broken.md",
    "decisions/undeclared.md",
    "decisions/doubled.md",
    "decisions/plain.md",
    "decisions/usable.md",
    "decisions/under-broken-rules.md",
    "decisions/reviewed.md",
];

fn write_seed_links(tree: &Path) -> Result<()> {
    let mut page = "---\ntype: index\n---\n# Records the tests write\n\n".to_owned();
    for path in SEED_LINKS {
        page.push_str("- [[");
        if path.starts_with(char::is_whitespace) {
            page.push_str("./");
        }
        page.push_str(path.strip_suffix(".md").unwrap_or(path));
        page.push_str("]]\n");
    }
    std::fs::write(tree.join("seed-links.md"), page)?;
    Ok(())
}

pub fn write_tree(tree: &Path) -> Result<()> {
    std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"server-test\"\n")?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    write_seed_links(tree)?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(
        tree.join("decisions/renewal.md"),
        "---\ntype: decision\nstatus: open\ntitle: Renewal terms\n---\nThe vendor renewal keeps the quarterly cadence.\n",
    )?;
    Ok(())
}

/// Removes the whole fixture, tree and directories alike.
pub fn remove_fixture(tree: &Path) -> Result<()> {
    let root = tree
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", tree.display()))?;
    remove_scratch(root)
}

/// The state and data directories one fixture tree uses.
pub fn tree_env(tree: &Path) -> Result<Vec<(String, String)>> {
    let root = tree
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", tree.display()))?;
    let text = |path: PathBuf| -> Result<String> {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("path is not valid UTF-8"))
    };
    Ok(vec![
        ("CTX_STATE_DIR".to_owned(), text(root.join("state"))?),
        ("CTX_DATA_DIR".to_owned(), text(root.join("data"))?),
    ])
}

/// A tree that is a clone of a bare remote, as the server's own tree is.
///
/// Returns the clone. The bare remote is `remote.git` beside it, and its source is the echo
/// fixture, so a test can fetch a real window and cite the records it stored.
pub fn fixture_clone(label: &str) -> Result<FixtureTree> {
    let root = scratch(label)?;
    let tree = FixtureTree::new(root);
    populate_fixture_clone(&tree.root)?;
    Ok(tree)
}

/// Populates an already owned fixture root.
pub fn populate_fixture_clone(root: &Path) -> Result<()> {
    let bare = root.join("remote.git");
    git(
        root,
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    )?;
    let seed = root.join("seed");
    git(root, &["init", "--initial-branch=main", "seed"])?;
    write_source_tree(&seed)?;
    git(&seed, &["add", "."])?;
    commit(&seed, "the starting tree")?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    git(&seed, &["remote", "add", "origin", bare_text])?;
    git(&seed, &["push", "--quiet", "origin", "main"])?;
    std::fs::remove_dir_all(&seed)?;
    git(root, &["clone", "--quiet", bare_text, "tree"])?;
    Ok(())
}

/// The bare remote beside a cloned fixture tree.
pub fn remote_of(tree: &Path) -> Result<PathBuf> {
    let root = tree
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", tree.display()))?;
    Ok(root.join("remote.git"))
}

/// A tree whose only source is the echo fixture, so a fetch stores citable records.
pub fn write_source_tree(tree: &Path) -> Result<()> {
    std::fs::create_dir_all(tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"server-write\"\n\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\n",
    )?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    write_seed_links(tree)?;
    std::fs::write(
        tree.join("index.md"),
        "---\ntype: index\n---\n# Index\n\nRecords live under decisions/.\n",
    )?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    Ok(())
}

/// Runs git in a directory and returns its trimmed standard output.
pub fn git(directory: &Path, arguments: &[&str]) -> Result<String> {
    git_with_env(directory, &[], arguments)
}

/// Runs git in a directory with extra environment, such as `GIT_INDEX_FILE`, and returns its
/// trimmed standard output.
pub fn git_with_env(
    directory: &Path,
    environment: &[(&str, &std::ffi::OsStr)],
    arguments: &[&str],
) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .envs(environment.iter().copied())
        .output()
        .with_context(|| format!("running git {}", arguments.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Commits everything staged in a repository under a fixed test identity.
///
/// Signing is off. A fixture commit means nothing about who made it, and a developer whose
/// `commit.gpgsign` is on would otherwise have every fixture commit here signed with their own
/// key — which is both a false assertion and, through the signing program, the slowest step of
/// these tests.
pub fn commit(directory: &Path, message: &str) -> Result<String> {
    commit_with_env(directory, &[], message)
}

/// [`commit`] with extra environment, such as `GIT_INDEX_FILE`.
pub fn commit_with_env(
    directory: &Path,
    environment: &[(&str, &std::ffi::OsStr)],
    message: &str,
) -> Result<String> {
    git_with_env(
        directory,
        environment,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--message",
            message,
        ],
    )?;
    git(directory, &["rev-parse", "HEAD"])
}

/// Runs one real fetch of the echo source, so the store holds citable records.
pub fn fetch_window(tree: &Path) -> Result<String> {
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{}:{}",
        fixtures.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = binary()
        .args([
            "--json",
            "--memory",
            tree_text,
            "fetch",
            "--window-end",
            "2026-01-01T00:00:00Z",
        ])
        .envs(tree_env(tree)?)
        .env("PATH", path)
        .output()
        .context("running ctx fetch")?;
    if !output.status.success() {
        bail!(
            "ctx fetch failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let value: Value = serde_json::from_slice(&output.stdout).context("decoding fetch output")?;
    value
        .get("data")
        .and_then(|data| data.get("window"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("fetch printed no window id"))
}

pub fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command.env("TOKIO_WORKER_THREADS", "4");
    command
}

/// Removes from `command` every variable a Google credential is read from, so a Gmail source it
/// runs finds none and never reaches Google.
pub fn without_google_credential(command: &mut Command) -> &mut Command {
    command
        .env_remove("CTX_SECRET_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE")
        .env_remove("CTX_CREDENTIAL_GOOGLE_FILE")
}

/// What one local `ctx` run produced.
#[derive(Debug)]
pub struct Local {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// Runs `ctx` locally against a tree, with the environment a test server also gets.
pub fn ctx_local(tree: &Path, arguments: &[&str]) -> Result<Local> {
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree_text])
        .args(arguments)
        .envs(tree_env(tree)?)
        .env_remove("CTX_SERVER")
        .output()
        .context("running ctx")?;
    Ok(Local {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
    })
}

/// Empties the state directory of `tree`'s server, as a container starts with one empty, so the
/// server rebuilds its record index from the share, and returns the path of that index's store.
pub fn empty_state(tree: &Path) -> Result<PathBuf> {
    let paths = ctx_local(tree, &["--json", "state", "path"])?;
    ensure!(
        paths.exit_code == 0,
        "ctx state path failed: {}",
        paths.stderr
    );
    let paths: Value = serde_json::from_str(&paths.stdout)?;
    let state = paths
        .pointer("/data/state_dir")
        .and_then(Value::as_str)
        .context("ctx state path named no state_dir")?;
    let store = paths
        .pointer("/data/store")
        .and_then(Value::as_str)
        .context("ctx state path named no store")?;
    std::fs::remove_dir_all(state)?;
    std::fs::create_dir_all(state)?;
    Ok(PathBuf::from(store))
}

/// Runs `ctx` as a remote client: no tree, a working directory that holds none, the
/// environment a dev box or a Kubernetes pod would carry, and no session the test does not name.
pub fn ctx_remote(
    cwd: &Path,
    environment: &[(&str, &str)],
    arguments: &[&str],
    stdin: Option<&str>,
) -> Result<Local> {
    let mut command = binary();
    command
        .args(arguments)
        .current_dir(cwd)
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("GCE_METADATA_HOST")
        .env_remove("CTX_IAM_CREDENTIALS_URL")
        .env_remove("CTX_SESSION")
        .env_remove("OMP_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in environment {
        command.env(name, value);
    }
    let mut child = command.spawn().context("running ctx as a remote client")?;
    if let Some(text) = stdin {
        let mut handle = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the client has no stdin"))?;
        std::io::Write::write_all(&mut handle, text.as_bytes())?;
    }
    let output = child.wait_with_output().context("waiting for ctx")?;
    Ok(Local {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code().unwrap_or(-1),
    })
}

/// A record that cites the echo fixture's stored message, so every check passes.
#[must_use]
pub fn cited_record() -> String {
    "---\n\
     type: decision\n\
     status: open\n\
     title: Keep the echo cadence\n\
     quote: \"echo C0EXAMPLE01\"\n\
     source: \"echo:C0EXAMPLE01/record\"\n\
     tier: 1\n\
     ---\n\
     The stream confirmed the cadence.\n"
        .to_owned()
}
/// One HTTP response from the server.
pub struct Reply {
    pub status: u16,
    pub body: Value,
    /// How many bytes the body held, as the request log counts them.
    pub bytes: usize,
    /// The protocol version the answer names in `X-Ctx-Protocol`, as it came.
    pub protocol: Option<String>,
}

impl Reply {
    pub fn field(&self, name: &str) -> Result<&Value> {
        self.body
            .get(name)
            .ok_or_else(|| anyhow!("response has no {name}: {}", self.body))
    }

    pub fn text(&self, name: &str) -> Result<&str> {
        self.field(name)?
            .as_str()
            .ok_or_else(|| anyhow!("{name} is not a string: {}", self.body))
    }
}

/// A `ctx serve` child process bound to loopback ports the kernel chose.
pub struct Server {
    child: ServerChild,
    /// The `--tailnet-listen` port, which every server has unless it was started
    /// [without one](Server::start_without_tailnet).
    pub tailnet: Option<SocketAddr>,
    pub ingress: Option<SocketAddr>,
    /// The `--local-listen` port, when the server was started with one.
    pub local: Option<SocketAddr>,
    client: reqwest::blocking::Client,
    /// Every line the server prints on standard output after its listener lines. A thread
    /// reads the pipe for the life of the server, so the server never writes into a pipe
    /// nobody reads. Tests share a server across threads, so the lines are behind a lock.
    stdout: Mutex<Receiver<String>>,
}

impl Server {
    /// Starts `ctx serve` on a tree with a tailnet listener, plus any extra arguments.
    pub fn start(tree: &Path, extra: &[&str]) -> Result<Self> {
        Self::start_with_env(tree, extra, &[])
    }

    /// Starts `ctx serve` with extra environment, as a container would carry.
    pub fn start_with_env(
        tree: &Path,
        extra: &[&str],
        environment: &[(&str, &str)],
    ) -> Result<Self> {
        let mut arguments = vec!["--tailnet-listen", "127.0.0.1:0"];
        arguments.extend_from_slice(extra);
        Self::launch(tree, &arguments, environment)
    }

    /// Starts `ctx serve` with only the listeners `extra` asks for, and no tailnet listener.
    pub fn start_without_tailnet(
        tree: &Path,
        extra: &[&str],
        environment: &[(&str, &str)],
    ) -> Result<Self> {
        Self::launch(tree, extra, environment)
    }

    fn launch(tree: &Path, arguments: &[&str], environment: &[(&str, &str)]) -> Result<Self> {
        Self::launch_with_stderr(tree, arguments, environment, supervisor::Output::Inherit)
    }

    pub fn start_with_stderr(tree: &Path, extra: &[&str], stderr: std::fs::File) -> Result<Self> {
        let mut arguments = vec!["--tailnet-listen", "127.0.0.1:0"];
        arguments.extend_from_slice(extra);
        Self::launch_with_stderr(tree, &arguments, &[], supervisor::Output::File(stderr))
    }

    fn launch_with_stderr(
        tree: &Path,
        arguments: &[&str],
        environment: &[(&str, &str)],
        stderr: supervisor::Output,
    ) -> Result<Self> {
        let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
        let mut command = binary();
        command
            .args(["--memory", tree_text, "serve"])
            .envs(tree_env(tree)?)
            .args(arguments);
        for (name, value) in environment {
            command.env(name, value);
        }
        let mut child = ServerChild::spawn(&mut command, supervisor::Output::Piped, stderr)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("ctx serve has no stdout"))?;
        let stdout = read_lines(stdout);
        let listeners = read_listeners(&stdout, arguments)?;
        Ok(Self {
            child,
            tailnet: listeners.tailnet,
            ingress: listeners.ingress,
            local: listeners.local,
            stdout: Mutex::new(stdout),
            client: reqwest::blocking::Client::builder()
                // Long enough to mean "the server is not answering" rather than "the box is
                // busy". One write forks a dozen git processes, and on a shared machine under
                // heavy load each fork costs a fraction of a second, so 30 seconds was a
                // report of the load average, not of the server.
                .timeout(Duration::from_secs(300))
                .build()?,
        })
    }

    /// Posts to the tailnet listener as a signed-in tailnet user.
    pub fn post_as(&self, user: &str, path: &str, body: &Value) -> Result<Reply> {
        self.post(
            self.tailnet_address()?,
            path,
            body,
            &[("Tailscale-User-Login", user)],
        )
    }

    pub fn post(
        &self,
        address: SocketAddr,
        path: &str,
        body: &Value,
        headers: &[(&str, &str)],
    ) -> Result<Reply> {
        let mut request = self
            .client
            .post(format!("http://{address}{path}"))
            .json(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().context("posting to ctx serve")?;
        reply(response)
    }

    pub fn get(&self, address: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Result<Reply> {
        let mut request = self.client.get(format!("http://{address}{path}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().context("getting from ctx serve")?;
        reply(response)
    }

    /// Sends a request whatever its answer, which may not be JSON or may have no body, and
    /// returns its status and how many bytes its body held.
    pub fn raw(
        &self,
        method: reqwest::Method,
        address: SocketAddr,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, usize)> {
        let mut request = self
            .client
            .request(method, format!("http://{address}{path}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().context("sending to ctx serve")?;
        let status = response.status().as_u16();
        Ok((status, response.bytes()?.len()))
    }

    /// Sends a `GET` whatever its answer, which may not be JSON or may have no body, and returns
    /// its status and the protocol version it names in `X-Ctx-Protocol`.
    pub fn protocol_of(&self, address: SocketAddr, path: &str) -> Result<(u16, Option<String>)> {
        let response = self
            .client
            .get(format!("http://{address}{path}"))
            .send()
            .context("getting from ctx serve")?;
        Ok((response.status().as_u16(), protocol_header(&response)))
    }

    /// Runs one allowlisted command over `/v1/command` as a tailnet user.
    pub fn command(&self, argv: &[&str]) -> Result<Reply> {
        self.post_as("ada@example.com", "/v1/command", &json!({ "argv": argv }))
    }

    pub fn tailnet_address(&self) -> Result<SocketAddr> {
        self.tailnet
            .ok_or_else(|| anyhow!("this server has no tailnet listener"))
    }

    pub fn ingress_address(&self) -> Result<SocketAddr> {
        self.ingress
            .ok_or_else(|| anyhow!("this server has no ingress listener"))
    }

    pub fn local_address(&self) -> Result<SocketAddr> {
        self.local
            .ok_or_else(|| anyhow!("this server has no local listener"))
    }

    /// The `ctx serve` process's id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Stops the server the way Cloud Run does, and waits for it to finish.
    pub fn terminate(&mut self) -> Result<()> {
        if self
            .child
            .try_wait()
            .context("waiting for ctx serve")?
            .is_some()
        {
            bail!("ctx serve had already stopped");
        }
        self.child
            .terminate()
            .context("sending SIGTERM to ctx serve")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(360);
        let status = loop {
            if let Some(status) = self.child.try_wait().context("waiting for ctx serve")? {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                self.child.stop_after(Duration::ZERO);
                bail!("ctx serve did not stop within 360 seconds");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if !status.success() {
            bail!("ctx serve stopped with {status}");
        }
        Ok(())
    }

    /// Stops the server the way Cloud Run does, and returns every line it printed on standard
    /// output after its listener lines: the request log, one line per request.
    pub fn stop_and_read_stdout(&mut self) -> Result<Vec<String>> {
        self.terminate()?;
        // The pipe closes when the server exits, which ends the thread that reads it.
        let stdout = self
            .stdout
            .get_mut()
            .map_err(|_| anyhow!("a thread reading the server's output panicked"))?;
        Ok(stdout.iter().collect())
    }

    /// Waits up to `within` for the server to log a request whose line holds every field of
    /// `fields`, and answers that line; `None` when it logged none in that time. The lines it
    /// reads on the way are gone: [`Server::stop_and_read_stdout`] no longer returns them.
    pub fn wait_for_log(&self, fields: &Value, within: Duration) -> Result<Option<Value>> {
        let wanted = fields
            .as_object()
            .context("the fields to wait for are not an object")?;
        let stdout = self
            .stdout
            .lock()
            .map_err(|_| anyhow!("a thread reading the server's output panicked"))?;
        let until = std::time::Instant::now() + within;
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            let Ok(line) = stdout.recv_timeout(left) else {
                return Ok(None);
            };
            let Ok(logged) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if wanted
                .iter()
                .all(|(name, value)| logged.get(name) == Some(value))
            {
                return Ok(Some(logged));
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(error) = self.child.force_stop() {
            eprintln!("cannot force-stop test server: {error}");
        }
    }
}

/// The `X-Ctx-Protocol` header of `response`, as text.
fn protocol_header(response: &reqwest::blocking::Response) -> Option<String> {
    response
        .headers()
        .get("x-ctx-protocol")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn reply(response: reqwest::blocking::Response) -> Result<Reply> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let protocol = protocol_header(&response);
    let text = response.text()?;
    if !content_type.starts_with("application/json") {
        bail!("response {status} is not JSON ({content_type}): {text}");
    }
    Ok(Reply {
        status,
        body: serde_json::from_str(&text).with_context(|| format!("decoding {text}"))?,
        bytes: text.len(),
        protocol,
    })
}

/// Reads `pipe` line by line on a thread of its own until it closes, and hands each line on.
pub fn read_lines(pipe: impl Read + Send + 'static) -> Receiver<String> {
    let (lines, read) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    read
}

/// The ports a server bound.
struct Listeners {
    tailnet: Option<SocketAddr>,
    ingress: Option<SocketAddr>,
    local: Option<SocketAddr>,
}

/// How long a test waits for `ctx serve` to print the listener lines it expects.
const LISTENER_WAIT: Duration = Duration::from_secs(300);

/// Reads the listener lines `ctx serve` prints once it is bound, waiting for each one
/// `arguments`, the server's own, asked for, and for no longer than [`LISTENER_WAIT`]: a server
/// that bound some of its ports and never the rest would otherwise keep the test waiting for
/// ever.
fn read_listeners(stdout: &Receiver<String>, arguments: &[&str]) -> Result<Listeners> {
    let expect_tailnet = arguments.contains(&"--tailnet-listen");
    let expect_ingress = arguments.contains(&"--listen");
    let expect_local = arguments.contains(&"--local-listen");
    let mut tailnet = None;
    let mut ingress = None;
    let mut local = None;
    let deadline = std::time::Instant::now() + LISTENER_WAIT;
    while let Ok(line) =
        stdout.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
    {
        if let Some(address) = line.strip_prefix("tailnet-listen ") {
            tailnet = Some(address.trim().parse()?);
        } else if let Some(address) = line.strip_prefix("local-listen ") {
            local = Some(address.trim().parse()?);
        } else if let Some(address) = line.strip_prefix("listen ") {
            ingress = Some(address.trim().parse()?);
        }
        if (!expect_tailnet || tailnet.is_some())
            && (!expect_ingress || ingress.is_some())
            && (!expect_local || local.is_some())
        {
            break;
        }
    }
    if expect_tailnet && tailnet.is_none() {
        bail!("ctx serve printed no tailnet listener");
    }
    if expect_local && local.is_none() {
        bail!("ctx serve printed no local listener");
    }
    Ok(Listeners {
        tailnet,
        ingress,
        local,
    })
}
