//! The git clone the server reads and writes.
//!
//! Records live in a git repository, so `ctx` drives the `git` command itself rather than
//! holding a second idea of what a commit is. Every call names the repository explicitly, so
//! no command depends on the process working directory.
//!
//! The graph repository is private, so every call to the remote — clone, fetch, pull and push
//! alike — carries a GitHub App installation token. It travels in git's environment as an
//! `http.extraheader`, never in the remote URL and never in a command line, so no other
//! process on the box reads it out of `/proc`.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crate::api::github;
use crate::credentials;
use crate::proc;

/// Names the remote a server or fetch container clones its tree from.
pub const REMOTE_ENV: &str = "CTX_MEMORY_REMOTE";

/// The file, in a clone's git directory, that says `ctx` made the clone itself from
/// [`REMOTE_ENV`]. It holds the remote's URL. git never commits or shows it.
const CLONE_MARK: &str = "ctx-memory-clone";

/// The file, in a clone's git directory, that the one command owning the clone — `ctx serve`
/// or `ctx fetch` — holds an exclusive lock on while it runs ([`Repo::hold_as_the_owner`]). A
/// second `ctx serve` refuses to start; a `ctx fetch` goes on, leaving the clone as it stands.
/// The file holds that command's name, so either message can name the holder. Its name ends in
/// no `.lock`, so no lock sweep sees it, and git does not know it.
const SERVE_MARK: &str = "ctx-memory-serve";

/// Another command that owns a clone holds it ([`Repo::hold_as_the_owner`]).
#[derive(Debug)]
pub struct Held {
    /// The command holding it, `serve` or `fetch`.
    pub holder: String,
    /// The clone it holds.
    pub root: String,
}

impl std::fmt::Display for Held {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "another ctx {} is running on {}: one command owns a clone at a time, because each \
             puts it back the way the remote has it as it starts, and two would do that under \
             each other's writes",
            self.holder, self.root
        )
    }
}

impl std::error::Error for Held {}

/// How long one call to the remote — a fetch or a push — may take before git is asked to stop.
///
/// The write lease lets another copy take over 30 seconds after the last check this copy
/// passed, and the writer checks the lease again right before each push. A push stopped at this
/// limit is asked to stop (SIGTERM) and killed a second later if it has not
/// ([`crate::proc`]), so it ends within 26 seconds, and lands, if it lands at all, while this
/// copy is still the one writer. Local work — a rebase, a fast-forward, a checkout — has no
/// limit, as a commit has none: stopped part way it would leave the clone half changed.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(25);

/// Whether `error` is a call to the remote that [`NETWORK_TIMEOUT`] stopped, rather than one
/// the remote or git answered with a failure: a fetch or a push whose effect on the remote
/// nobody saw. A stopped push may have landed, so [`Repo::push`] asks the remote before it calls
/// it anything; a stopped fetch changed nothing in the clone.
#[must_use]
pub fn stopped_at_its_limit(error: &anyhow::Error) -> bool {
    error.is::<proc::TimedOut>()
}

/// How long a first clone may take. It carries the whole history, and no lease waits on it.
const CLONE_TIMEOUT: Duration = Duration::from_secs(300);

/// What a credential has to let git do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// Clone, fetch and pull.
    Read,
    /// Everything a read does, and push.
    Write,
}

/// What git sends to prove it may read or write a remote.
///
/// The value is an `Authorization` header git adds to every HTTP request. It is kept out of
/// the remote URL, so it never reaches `.git/config`, a reflog or an error message, and out
/// of argv, so it is not readable from `/proc/<pid>/cmdline`.
#[derive(Clone)]
pub struct Credential {
    token: String,
    header: String,
}

impl Credential {
    /// Wraps one GitHub installation token as the header git sends.
    #[must_use]
    fn github(token: &str) -> Self {
        let header = format!(
            "Authorization: Basic {}",
            STANDARD.encode(format!("x-access-token:{token}"))
        );
        Self {
            token: token.to_owned(),
            header,
        }
    }

    /// Puts the credential in git's environment for one command.
    fn apply(&self, command: &mut Command) {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraheader")
            .env("GIT_CONFIG_VALUE_0", &self.header);
    }

    /// Text git printed, with the token and its reversible Basic credential taken out.
    ///
    /// git errors and HTTP traces reach callers of the server, so neither representation may
    /// appear in them.
    fn redact(&self, text: &str) -> String {
        text.replace(
            self.header.trim_start_matches("Authorization: Basic "),
            "[redacted]",
        )
        .replace(&self.token, "[redacted]")
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Credential(github installation token)")
    }
}

/// The tokens minted so far, one per remote and access level, kept until they are nearly
/// expired. A copy of the server pulls every minute, and a token lives an hour: minting one
/// per git call would cost two GitHub API calls a minute for nothing.
static MINTED: LazyLock<Mutex<BTreeMap<(String, Access), github::InstallationToken>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// The credential a remote needs, or `None` when it needs none.
///
/// With a token secret (`CTX_SECRET_GITHUB_TOKENS`), the credential is the token of the
/// installation on the remote's owner's account, read from the secret's newest version on every
/// call: the minter replaces each token well within its hour, and nothing here knows when the
/// one it read runs out. It needs no JWT and no installation lookup, and the minter's tokens are
/// read-only, so a push with one is refused.
///
/// Otherwise a remote that is not GitHub, and a machine where no source names the `github_app`
/// credential, keep whatever git itself is configured with. A `github_app` credential that is
/// named but cannot be read or parsed is an error, so `ctx` stops with that error instead of
/// running git without a credential, which a private remote refuses without saying why. A
/// token is only ever sent over HTTPS, or to a loopback address, which a test's own GitHub
/// runs on and which no network carries.
///
/// # Errors
///
/// Returns an error when the token secret cannot be read or holds no token for the remote's
/// owner, when an app key variable is set beside `CTX_SECRET_GITHUB_TOKENS`, when the
/// `github_app` credential is named but cannot be read or parsed, or when GitHub refuses the
/// installation lookup or the mint.
pub fn credential_for(
    url: &str,
    config: &credentials::Config,
    access: Access,
) -> Result<Option<Credential>> {
    if !carries_a_token(url) {
        return Ok(None);
    }
    let Some((owner, repository)) = github::repository_of(url) else {
        return Ok(None);
    };
    if github::reads_a_token_secret()? {
        let tokens = github::InstallationTokens::read()?;
        let token = tokens
            .for_owner(&owner)
            .with_context(|| format!("no credential for {owner}/{repository}, the remote {url}"))?;
        return Ok(Some(Credential::github(token)));
    }
    let key = (url.to_owned(), access);
    {
        let held = MINTED
            .lock()
            .map_err(|_| anyhow!("the git credential cache was poisoned"))?;
        if let Some(minted) = held.get(&key).filter(|minted| minted.usable()) {
            return Ok(Some(Credential::github(&minted.token)));
        }
    }
    if !credentials::configured(config, github::CREDENTIAL) {
        return Ok(None);
    }
    let app = github::App::load(config).context("loading the github_app credential")?;
    let installation = app.installation_for(&owner, &repository)?;
    let request = match access {
        Access::Read => github::TokenRequest::contents_read(&repository),
        Access::Write => github::TokenRequest::contents_write(&repository),
    };
    let minted = app.installation_token(installation, &request)?;
    let credential = Credential::github(&minted.token);
    MINTED
        .lock()
        .map_err(|_| anyhow!("the git credential cache was poisoned"))?
        .insert(key, minted);
    Ok(Some(credential))
}

/// Whether a token may be sent to this URL at all.
fn carries_a_token(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://[::1]:")
        || url.starts_with("http://localhost:")
}

/// One git repository holding a context tree.
///
/// Every call to git is a process, and under load a process costs far more than the question
/// it answers: one rejected push used to ask git six times who the remote was and twice which
/// branch it was on. Neither can change while one write is in flight, so each is read once.
#[derive(Debug, Clone, Default)]
pub struct Repo {
    root: PathBuf,
    credential: Option<Credential>,
    /// `origin`'s URL, or `None` when this repository has no `origin`.
    remote: std::cell::OnceCell<Option<String>>,
    /// The branch the clone is on. A write stays on the branch it started on, and a rebase
    /// keeps it.
    branch: std::cell::OnceCell<String>,
    /// Where this repository's `.git` is.
    git_dir: std::cell::OnceCell<PathBuf>,
    /// How long one call to the remote may take; [`NETWORK_TIMEOUT`] unless a test says.
    network_timeout: Option<Duration>,
}

/// Who a commit is attributed to.
#[derive(Debug, Clone)]
pub struct Author {
    pub name: String,
    pub email: String,
}

/// What [`Repo::open`] fails with when `root` is in no git repository at all. Every other
/// failure to open one is git failing on a repository that is there.
#[derive(Debug)]
struct NotARepository(PathBuf);

impl std::fmt::Display for NotARepository {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} is not a git repository", self.0.display())
    }
}

impl std::error::Error for NotARepository {}

#[cfg(test)]
impl Repo {
    /// This repository with `timeout` for each call to the remote, in place of
    /// [`NETWORK_TIMEOUT`], for a test elsewhere in the crate that holds a fetch open.
    #[must_use]
    pub(crate) fn with_network_timeout(mut self, timeout: Duration) -> Self {
        self.network_timeout = Some(timeout);
        self
    }
}

impl Repo {
    /// Opens the repository rooted at `root`, with no credential for its remote.
    ///
    /// Only a call that reaches the remote needs one; a caller that pulls, fetches or pushes
    /// opens the repository with [`Repo::open_with_credential`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is not inside a git repository, or when git cannot open
    /// the one it is in.
    pub fn open(root: &Path) -> Result<Self> {
        let repo = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        let arguments = ["rev-parse", "--absolute-git-dir"];
        let mut command = repo.command(&arguments);
        // Only git's own words tell "there is no repository here" from a repository it cannot
        // read, and it words them in the reader's language unless told otherwise.
        command.env("LC_ALL", "C");
        let output = command.output().with_context(|| {
            format!("running git {} in {}", arguments.join(" "), root.display())
        })?;
        if !output.status.success() {
            let reason = repo.reason(&output.stdout, &output.stderr);
            if output.status.code() == Some(128) && reason.contains("not a git repository") {
                return Err(NotARepository(root.to_path_buf()).into());
            }
            bail!(
                "git cannot open the repository at {} ({}): {reason}",
                root.display(),
                output.status
            );
        }
        let git_dir = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let _ = repo.git_dir.set(PathBuf::from(git_dir));
        Ok(repo)
    }

    /// Opens the repository and mints the credential its remote needs.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is not a git repository, when git cannot read its remote,
    /// when the `github_app` credential is named but cannot be read or parsed, or when GitHub
    /// refuses to mint the token the remote needs.
    pub fn open_with_credential(
        root: &Path,
        config: &credentials::Config,
        access: Access,
    ) -> Result<Self> {
        Self::open(root)?.with_credential(config, access)
    }

    /// Mints the credential this repository's remote needs, for a repository already open.
    ///
    /// Kept apart from [`Repo::open`] so a caller can tell "this is not a git repository" from
    /// "GitHub would not mint the token", which are different troubles.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot read the remote, when the `github_app` credential is
    /// named but cannot be read or parsed, or when GitHub refuses to mint the token the remote
    /// needs.
    pub fn with_credential(mut self, config: &credentials::Config, access: Access) -> Result<Self> {
        if let Some(url) = self.remote_url()? {
            self.credential = credential_for(&url, config, access)?;
        }
        Ok(self)
    }

    /// Opens the repository rooted at `root`, or returns `None` when `root` is in none.
    ///
    /// # Errors
    ///
    /// Returns an error when there is a repository and git cannot open it: a configuration it
    /// cannot read, a directory it does not trust, a git that could not start or was killed.
    /// None of those means the tree has no `main` to follow, and a caller that took them for
    /// "no repository" would follow nothing and report nothing wrong.
    pub fn open_optional(root: &Path) -> Result<Option<Self>> {
        match Self::open(root) {
            Ok(repo) => Ok(Some(repo)),
            Err(error) if error.is::<NotARepository>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The URL of `origin` — as git will contact it, after any `insteadOf` rewriting — or
    /// `None` when this repository has no `origin`.
    ///
    /// Read once and kept: a repository does not change its remote while `ctx` is using it. A
    /// failure is not kept, so the next call asks again.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot answer: it could not start, was killed, or could not
    /// read its configuration. None of those says the repository has no remote. Taken for
    /// "no remote", one such failure during a write skipped the pull and the push, and the
    /// write answered 200 for a commit nobody published.
    pub fn remote_url(&self) -> Result<Option<String>> {
        if let Some(remote) = self.remote.get() {
            return Ok(remote.clone());
        }
        // `git remote get-url` exits 2 when there is no such remote.
        let remote = self.query(&["remote", "get-url", "origin"], 2)?;
        let _ = self.remote.set(remote.clone());
        Ok(remote)
    }

    /// Whether git ignores `path`, a path relative to the root.
    ///
    /// A file at an ignored path is one no commit takes, no clean removes and the tree does
    /// not load. A tracked file is never ignored, whatever the ignore rules say.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot answer.
    pub fn ignores(&self, path: &str) -> Result<bool> {
        let arguments = ["check-ignore", "--quiet", "--", path];
        let mut command = self.command(&arguments);
        // `check-ignore` takes no pathspec magic, `literal` included, and refuses to run under
        // it. It reads its argument as a name, not a pattern.
        command.env_remove("GIT_LITERAL_PATHSPECS");
        Ok(self.answer(command, &arguments, 1)?.is_some())
    }

    /// The branch this clone is on, read once.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot name the branch.
    pub fn branch(&self) -> Result<String> {
        if let Some(branch) = self.branch.get() {
            return Ok(branch.clone());
        }
        let branch = self.run(&["rev-parse", "--abbrev-ref", "HEAD"])?;
        let _ = self.branch.set(branch.clone());
        Ok(branch)
    }

    /// The commit the working tree is on.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot resolve `HEAD`, as in a repository with no commit.
    pub fn head(&self) -> Result<String> {
        self.run(&["rev-parse", "HEAD"])
    }

    /// Every uncommitted change, as `git status --porcelain` names it, each file git does not
    /// track included. Empty when the working tree and index match `HEAD`.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot report the status.
    pub fn uncommitted(&self) -> Result<Vec<String>> {
        Ok(self
            .run(&["status", "--porcelain", "--untracked-files=all"])?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Everything this tree holds that the remote does not, each as a line a person reads: a
    /// rebase left in progress, every uncommitted change as `git status` names it, and every
    /// commit the upstream does not have, by its short hash and subject. Empty when the tree
    /// holds nothing the remote lacks.
    ///
    /// In a tree somebody keeps, each of these is their work. The server neither throws it
    /// away nor publishes it: a commit of theirs would reach `main` with the server's next
    /// push, with none of the checks a write through the server gets.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot report the status or the log.
    pub fn unpublished(&self) -> Result<Vec<String>> {
        let mut work = Vec::new();
        if self.rebase_in_progress() {
            work.push("a rebase in progress".to_owned());
        }
        work.extend(self.uncommitted()?);
        if self.has_remote()? && self.has_upstream()? {
            for commit in self
                .run(&["log", "--format=%h %s", "@{upstream}..HEAD"])?
                .lines()
            {
                work.push(format!(
                    "the commit {commit}, which the remote does not have"
                ));
            }
        }
        Ok(work)
    }

    /// Whether `ctx` made this clone itself from [`REMOTE_ENV`], so the remote is the record
    /// and nothing in the clone is anybody's work.
    ///
    /// Every other tree is somebody's: `ctx` reads it and writes records into it, but never
    /// throws away what it holds.
    #[must_use]
    pub fn cloned_by_ctx(&self) -> bool {
        self.git_dir
            .get()
            .is_some_and(|git_dir| git_dir.join(CLONE_MARK).is_file())
    }

    /// Whether git stopped part-way through a rebase and is waiting for a person.
    ///
    /// Until that state is cleared, every `pull` fails, so a clone left this way answers no
    /// write and follows no merge.
    #[must_use]
    pub fn rebase_in_progress(&self) -> bool {
        let Some(git_dir) = self.git_dir.get() else {
            return false;
        };
        git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists()
    }

    /// The files git could not join and left for a person to resolve, as
    /// `git diff --name-only --diff-filter=U` names them: empty when nothing conflicts.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot list them.
    pub fn unmerged(&self) -> Result<Vec<String>> {
        Ok(self
            .run(&["diff", "--name-only", "--diff-filter=U"])?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Abandons a rebase git stopped part-way through, if there is one.
    ///
    /// "There was none" is not a failure, and neither is a rebase git will not abandon: the
    /// caller is recovering from something that already went wrong and has its own answer to
    /// give either way.
    pub fn abort_rebase(&self) {
        if self.rebase_in_progress() {
            let _ = self.run(&["rebase", "--abort"]);
        }
    }

    /// Puts the clone back on `commit`, throwing away everything added since, including a
    /// rebase git stopped part-way through and files git does not track.
    ///
    /// A write that failed is undone by going back to the commit the clone was on when the
    /// write started. That is exact: it removes what this write added and nothing else, so a
    /// commit somebody else left in this clone is never thrown away with it, and it costs no
    /// call to the remote.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot reset or clean the tree.
    pub fn reset_to(&self, commit: &str) -> Result<()> {
        // A rebase still in progress owns the index, so it goes first.
        self.abort_rebase();
        self.run(&["reset", "--hard", commit])?;
        self.run(&["clean", "-fd"])?;
        Ok(())
    }

    /// Throws away everything this clone holds that the remote does not.
    ///
    /// For a clone this process made and owns — a container's, cloned from
    /// `CTX_MEMORY_REMOTE` — the remote is the record: a commit that is only here is one
    /// whose caller was told the write failed, and publishing it later would publish a record
    /// nobody was told about. A tree somebody keeps and works in is not reset this way; it is
    /// theirs, and so is every commit in it.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot fetch, reset or clean the tree.
    pub fn reset_to_remote(&self) -> Result<()> {
        self.abort_rebase();
        if self.has_remote()? {
            self.fetch()?;
            self.run(&["reset", "--hard", "@{upstream}"])?;
        } else {
            self.run(&["reset", "--hard", "HEAD"])?;
        }
        self.run(&["clean", "-fd"])?;
        Ok(())
    }

    /// Throws away what a clone `ctx` made holds outside a write — files nobody committed, a
    /// rebase left in progress, a commit the remote does not have — and says whether there was
    /// any.
    ///
    /// Outside a write none of that is anybody's work: it is what a write whose rollback
    /// failed left behind, and a commit among it is one whose caller was told the write
    /// failed. Left in place, the next push would publish it and the tree the server serves
    /// would carry it. A tree somebody keeps is theirs and is never touched.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot report the clone's state, or cannot put it back the
    /// way the remote has it.
    pub fn discard_strays(&self) -> Result<bool> {
        if !self.cloned_by_ctx() {
            return Ok(false);
        }
        if self.wedged()?.is_none() && self.uncommitted()?.is_empty() {
            return Ok(false);
        }
        self.reset_to_remote()?;
        Ok(true)
    }

    /// Updates the remote-tracking branches from `origin`.
    ///
    /// It runs git's automatic maintenance for none of it (`--no-auto-maintenance`). Every
    /// other git call runs that maintenance in the foreground ([`Repo::command`]), which is
    /// right for a call with no time limit: it finishes under the tree lock. A fetch is
    /// bounded ([`NETWORK_TIMEOUT`]), and a repack inside it would count against that bound,
    /// so a clone large enough would fail every fetch, and every write and follow pass with
    /// it, after the download had already succeeded. A commit, a merge or a rebase runs the
    /// maintenance a fetch leaves.
    ///
    /// # Errors
    ///
    /// Returns an error when the fetch fails.
    pub fn fetch(&self) -> Result<()> {
        self.run_bounded(
            &["fetch", "--quiet", "--no-auto-maintenance", "origin"],
            &[],
        )?;
        Ok(())
    }

    /// Why this clone cannot be the start of a write or a follow pass, or `None` when it can.
    ///
    /// - A rebase left in progress, or a clone and a remote that have each moved on from the
    ///   other: from either state `pull --ff-only` fails, so every write and every follow pass
    ///   fails until something clears it.
    /// - A clone `ctx` made that holds a lock file git left ([`Repo::stale_locks`]): every git
    ///   call that takes that lock fails. Every git `ctx` runs in the clone runs under the tree
    ///   lock, as this check does, and automatic maintenance runs inside those calls rather
    ///   than detaching from them ([`Repo::command`]), so no git of `ctx`'s holds a lock while
    ///   this check reads. One a person's own git holds, or a killed copy's, reads as wedged
    ///   until it ends: the next start keeps it while it is young ([`Repo::remove_stale_locks`]).
    ///   In a tree somebody keeps, a lock is never read at all.
    /// - A clone `ctx` made that holds a commit the remote does not have. Outside a write that
    ///   commit is one whose caller was told the write failed, and the next push would publish
    ///   it. A tree somebody keeps may be ahead of the remote: those commits are theirs to push.
    ///
    /// A repository with no remote, or a branch with no upstream, is never wedged but for a
    /// lock file.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot report the status of the branch, or the git directory
    /// cannot be listed.
    pub fn wedged(&self) -> Result<Option<&'static str>> {
        if self.cloned_by_ctx() && !self.stale_locks()?.is_empty() {
            return Ok(Some(
                "git left a lock file in the clone, so every git call that takes that lock \
                 fails until the lock is ten minutes old and the copy restarts, which removes \
                 it",
            ));
        }
        if self.rebase_in_progress() {
            return Ok(Some(
                "a rebase was left in progress, so no pull can run and no write can be published",
            ));
        }
        if !self.has_remote()? || !self.has_upstream()? {
            return Ok(None);
        }
        if self.is_ancestor("HEAD", "@{upstream}") {
            return Ok(None);
        }
        if !self.is_ancestor("@{upstream}", "HEAD") {
            return Ok(Some(
                "the clone and the remote have each moved on from the other, so no write can be \
                 published",
            ));
        }
        if self.cloned_by_ctx() {
            return Ok(Some(
                "the clone holds a commit the remote does not have, which the next push would \
                 publish although its caller was told the write failed",
            ));
        }
        Ok(None)
    }

    /// Whether `ancestor` is `descendant` or one of its ancestors.
    fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        self.run(&["merge-base", "--is-ancestor", ancestor, descendant])
            .is_ok()
    }

    /// The lock files in this repository's git directory: `.git/*.lock` and every `*.lock`
    /// under `.git/refs`, where git takes the locks a commit, a fetch, a reset or a ref update
    /// holds. git removes each when it ends, and when it is asked to stop; one left behind is a
    /// git that was killed, or one still running.
    ///
    /// # Errors
    ///
    /// Returns an error when the git directory cannot be listed.
    pub fn stale_locks(&self) -> Result<Vec<PathBuf>> {
        let Some(git_dir) = self.git_dir.get() else {
            return Ok(Vec::new());
        };
        let mut locks = Vec::new();
        let mut pending = vec![(git_dir.clone(), false)];
        while let Some((directory, recurse)) = pending.pop() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("listing {}", directory.display()))
                }
            };
            for entry in entries {
                let entry = entry.with_context(|| format!("listing {}", directory.display()))?;
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .with_context(|| format!("reading {}", path.display()))?;
                if kind.is_dir() {
                    if recurse || path == git_dir.join("refs") {
                        pending.push((path, true));
                    }
                } else if path
                    .extension()
                    .is_some_and(|extension| extension == "lock")
                {
                    locks.push(path);
                }
            }
        }
        locks.sort();
        Ok(locks)
    }

    /// Takes the lock that makes this command the only owner of the clone, and holds it as
    /// long as the returned file is open: for the command's whole run.
    ///
    /// `ctx serve` and `ctx fetch` own the clone they work in: each resets it to the remote as
    /// it starts, removing lock files and whatever a stopped copy left, so two of them at once
    /// would do that under each other's writes. Each takes this lock before it touches
    /// anything. A second `ctx serve` then refuses, having changed nothing, since it would
    /// serve a clone another copy writes in; a `ctx fetch` goes on with the clone left as it
    /// stands, reading the tree as the owner left it and writing its windows to the share
    /// ([`crate::cli`]). `kind` names the command, and goes into the file so either message
    /// can name the holder. On Cloud Run each copy has a filesystem of its own, so this is for
    /// a clone that persists: a dev box, or a container somebody runs twice.
    ///
    /// The lock file sits in the git directory, beside the clone's mark, and its name ends in
    /// no `.lock`, so no lock sweep ([`Repo::stale_locks`]) ever sees it. git does not know it.
    /// It is an `flock`, so the kernel frees it when the holder dies, however it dies.
    ///
    /// # Errors
    ///
    /// Returns [`Held`] when another command holds it, and an error when the file cannot be
    /// opened, locked or written.
    pub fn hold_as_the_owner(&self, kind: &str) -> Result<std::fs::File> {
        let git_dir = self
            .git_dir
            .get()
            .ok_or_else(|| anyhow!("{} has no git directory", self.root.display()))?;
        let path = git_dir.join(SERVE_MARK);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                file.set_len(0)
                    .with_context(|| format!("writing {}", path.display()))?;
                std::io::Write::write_all(&mut file, kind.as_bytes())
                    .with_context(|| format!("writing {}", path.display()))?;
                Ok(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let holder = std::fs::read_to_string(&path).unwrap_or_default();
                let holder = holder.trim();
                let holder = if holder.is_empty() { "serve" } else { holder }.to_owned();
                Err(anyhow!(Held {
                    holder,
                    root: self.root.display().to_string(),
                }))
            }
            Err(error) => Err(error).with_context(|| format!("locking {}", path.display())),
        }
    }

    /// How old a lock file must be before a start removes it.
    ///
    /// A git that is running holds a lock for well under a second: the longest `ctx` runs is a
    /// push, bounded at [`NETWORK_TIMEOUT`], and it holds no ref lock while it talks to the
    /// remote. A killed server's git is no longer killed with it, since each git runs in a
    /// process group of its own ([`Repo::command`]), so a quick restart can meet one that is
    /// still running. A lock older than this is one no live git is waiting on.
    const LOCK_IS_STALE_AFTER: Duration = Duration::from_secs(600);

    /// Removes the lock files of a clone `ctx` made that are older than
    /// [`Repo::LOCK_IS_STALE_AFTER`] ([`Repo::stale_locks`]), and returns them.
    ///
    /// Only for a command that owns the clone, `ctx serve` or `ctx fetch` as it starts. Even
    /// then a git of someone else's may be running in it — a person's on a dev box, or one of a
    /// copy that was killed — so a lock young enough to be theirs is left, and the git that
    /// holds it keeps it. A tree somebody keeps is never touched at all.
    ///
    /// # Errors
    ///
    /// Returns an error when the git directory cannot be listed, a lock's age cannot be read,
    /// or a lock cannot be removed.
    pub fn remove_stale_locks(&self) -> Result<Vec<PathBuf>> {
        if !self.cloned_by_ctx() {
            return Ok(Vec::new());
        }
        let mut removed = Vec::new();
        for lock in self.stale_locks()? {
            let age = std::fs::metadata(&lock)
                .and_then(|metadata| metadata.modified())
                .with_context(|| format!("reading the age of {}", lock.display()))?
                .elapsed()
                .unwrap_or_default();
            if age < Self::LOCK_IS_STALE_AFTER {
                continue;
            }
            match std::fs::remove_file(&lock) {
                // A git of its own may have ended and removed it since the listing.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("removing {}", lock.display()))
                }
                Ok(()) => removed.push(lock),
            }
        }
        Ok(removed)
    }

    /// Which of `paths` hold other bytes at commit `to` than at commit `from`, a file added or
    /// removed included, in the order `paths` names them. Empty when `paths` is.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot compare the two commits.
    pub fn changed_between(&self, from: &str, to: &str, paths: &[String]) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut arguments = vec![
            "diff",
            "-z",
            "--name-only",
            "--no-renames",
            "--relative",
            from,
            to,
            "--",
        ];
        arguments.extend(paths.iter().map(String::as_str));
        // `-z` delimits names, not lines: leading whitespace belongs to the first path,
        // so `run`'s trimming would hide a changed record whose name starts with it.
        let output = self
            .command(&arguments)
            .output()
            .context("comparing guarded record paths")?;
        if !output.status.success() {
            bail!(
                "git {} failed: {}",
                arguments.join(" "),
                self.reason(&output.stdout, &output.stderr)
            );
        }
        let changed: Vec<&[u8]> = output.stdout.split(|byte| *byte == b'\0').collect();
        Ok(paths
            .iter()
            .filter(|path| changed.contains(&path.as_bytes()))
            .cloned()
            .collect())
    }

    /// Fast-forwards the current branch onto its upstream, doing nothing when there is no
    /// remote: fetches, then `git merge --ff-only @{upstream}`, as `git pull --ff-only` does.
    ///
    /// Only the fetch talks to the remote, so only the fetch is bounded ([`NETWORK_TIMEOUT`]),
    /// as [`Repo::pull_rebase`]'s is. The fast-forward is local work: stopped part way it would
    /// leave the working tree half checked out or a ref lock behind, and would buy nothing.
    ///
    /// A branch with no upstream is refused, as `git pull` refuses it. [`Repo::unpublished`]
    /// sees a commit the remote lacks only through the upstream, so this refusal is what stops a
    /// write from publishing a person's own commit on such a branch.
    ///
    /// # Errors
    ///
    /// Returns an error when the fetch fails, the branch has no upstream, or the fast-forward
    /// fails or would need a merge.
    pub fn pull_ff_only(&self) -> Result<()> {
        if !self.has_remote()? {
            return Ok(());
        }
        self.fetch()?;
        self.run(&["merge", "--ff-only", "--quiet", "@{upstream}"])?;
        Ok(())
    }

    /// Replays local commits on top of the remote branch, as `committer`: fetches it, then
    /// rebases onto it as `git pull --rebase` does, from the fork point the remote-tracking
    /// branch's reflog gives.
    ///
    /// Only the fetch talks to the remote, so only the fetch is bounded ([`NETWORK_TIMEOUT`]).
    /// The rebase is local work, as a commit is: a time limit that stopped it part way would
    /// leave a rebase in progress, which a write reads as a conflict although no change met
    /// another, and would buy nothing, since no remote can hold it open. A loaded disk that slows
    /// it holds the tree lock longer, as it does a slow commit.
    ///
    /// A rebase writes a new commit for every one it replays, and each one needs a committer.
    /// The caller of the write is that committer, as they are of the commit itself
    /// ([`Repo::commit`]): a container has no git identity of its own, and git stops a rebase
    /// part-way through rather than guess one. The replayed commits are not signed, for the
    /// reason the commit is not.
    ///
    /// # Errors
    ///
    /// Returns an error when the fetch fails, starting no rebase, or when the rebase fails,
    /// leaving the repository as git left it.
    pub fn pull_rebase(&self, committer: &Author) -> Result<()> {
        self.fetch()?;
        let upstream = self.remote_branch()?;
        self.run_with_env(
            &[
                "-c",
                "commit.gpgsign=false",
                "rebase",
                "--quiet",
                "--no-autostash",
                "--fork-point",
                &upstream,
            ],
            &[
                ("GIT_COMMITTER_NAME", committer.name.as_str()),
                ("GIT_COMMITTER_EMAIL", committer.email.as_str()),
            ],
        )?;
        Ok(())
    }

    /// Commits the given paths, attributing the commit to `author`.
    ///
    /// The commit is not signed. It is the caller's record, not this machine's: the server
    /// writes it on behalf of whoever asked, and a signature from the box's own key would
    /// assert that the key's owner wrote it. It also keeps a write working on a machine whose
    /// `commit.gpgsign` is on and whose signing key is absent or locked, which a container's
    /// is, and saves a signing subprocess on every write.
    ///
    /// # Errors
    ///
    /// Returns an error when staging or committing fails.
    pub fn commit(&self, paths: &[String], message: &str, author: &Author) -> Result<String> {
        let mut add = vec!["add", "--"];
        add.extend(paths.iter().map(String::as_str));
        self.run(&add)?;
        let identity = format!("{} <{}>", author.name, author.email);
        self.run_with_env(
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "--author",
                &identity,
                "--message",
                message,
            ],
            &[
                ("GIT_COMMITTER_NAME", author.name.as_str()),
                ("GIT_COMMITTER_EMAIL", author.email.as_str()),
            ],
        )?;
        self.head()
    }

    /// Whether this repository has an `origin` to pull from and push to.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be run at all.
    pub fn has_remote(&self) -> Result<bool> {
        Ok(self.remote_url()?.is_some())
    }

    /// Whether the branch the working tree is on has an upstream: `branch.<branch>.remote`
    /// is set, which git answers with status 1 when it is not. Any other failure is an
    /// error, never "no upstream": read as none, it would let a write publish commits the
    /// remote does not have.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot name the branch or read its configuration.
    pub fn has_upstream(&self) -> Result<bool> {
        let key = format!("branch.{}.remote", self.branch()?);
        Ok(self.query(&["config", "--get", &key], 1)?.is_some())
    }

    /// Pushes the current branch, reporting a remote that moved on rather than failing.
    ///
    /// A push that did not end cleanly is not read from git's exit code or its message,
    /// neither of which says whether the remote moved its branch: a push can land and still
    /// fail afterwards, when the connection breaks or the remote's own process fails, and a
    /// push stopped at its time limit may have landed too, because the remote moves its
    /// branch before it runs `post-receive` and git waits for that hook. So the remote is
    /// fetched, within the same bound, and asked:
    ///
    /// - a remote that holds `HEAD` took the push: [`Push::Pushed`];
    /// - a remote that carries a commit this branch does not moved on: [`Push::Rejected`], and
    ///   the caller rebases and pushes again;
    /// - a remote that could not be asked: [`Push::Unknown`];
    /// - a remote that does not hold `HEAD`, after a push that failed on its side
    ///   (`git::push_failure` reads that from what git printed) or was stopped at its time limit:
    ///   [`Push::RemoteFailed`], and the same push may land when it is made again, since the
    ///   remote did not hold it when asked;
    /// - anything else did not take the push, and is an error.
    ///
    /// A caller is never told a published write failed.
    ///
    /// The push names `origin`, so git updates the remote-tracking branch with it and the
    /// credential travels in the environment rather than in the URL.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote neither took the push nor moved on.
    pub fn push(&self) -> Result<Push> {
        if !self.has_remote()? {
            return Ok(Push::Pushed);
        }
        let branch = self.branch()?;
        let refspec = format!("HEAD:{branch}");
        // git words its failures, and the C library its connection errors, in English only
        // under the C locale, and `push_failure` reads those words.
        let (failed, again) =
            match self.call_remote(&["push", "origin", &refspec], &[("LC_ALL", "C")]) {
                Ok(output) if output.success() => return Ok(Push::Pushed),
                Ok(output) => (
                    anyhow!("git push failed: {}", self.said(output.stderr.as_bytes())),
                    push_failure::on_the_remotes_side(output.code, &output.stderr),
                ),
                Err(stopped) => {
                    let at_its_limit = stopped_at_its_limit(&stopped);
                    (stopped, at_its_limit)
                }
            };
        self.settle(&branch, failed, again)
    }

    /// The remote's copy of the branch this clone is on, `origin/<branch>`, as the last fetch
    /// left it. It names the branch, so it still holds while a rebase has `HEAD` detached.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot name the branch.
    pub fn remote_branch(&self) -> Result<String> {
        Ok(format!("origin/{}", self.branch()?))
    }

    /// What a push that did not end cleanly did, as the remote now says. `again` is whether the
    /// push, should the remote not hold the commit, may land when it is made again: git said it
    /// failed on the remote's side, or it was stopped at its time limit. A stopped push may have
    /// landed, so only the look at the remote tells; one that cannot be had is
    /// [`Push::Unknown`], never a push to make again.
    fn settle(&self, branch: &str, failed: anyhow::Error, again: bool) -> Result<Push> {
        if let Err(unread) = self.fetch() {
            return Ok(Push::Unknown(format!(
                "{failed:#}, and the fetch that would show whether it landed failed too: \
                 {unread:#}"
            )));
        }
        let remote = format!("origin/{branch}");
        if self.is_ancestor("HEAD", &remote) {
            return Ok(Push::Pushed);
        }
        // A remote that moved on carries a commit this branch does not. A branch the remote
        // does not have at all did not move: the push just did not land.
        let carried = self
            .run(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{remote}^{{commit}}"),
            ])
            .is_ok();
        if carried && !self.is_ancestor(&remote, "HEAD") {
            return Ok(Push::Rejected(format!("{failed:#}")));
        }
        let failed = failed.context("the remote does not hold the commit");
        if again {
            return Ok(Push::RemoteFailed(format!("{failed:#}")));
        }
        Err(failed)
    }

    /// What git printed, trimmed, with any credential taken out of it.
    fn said(&self, output: &[u8]) -> String {
        let text = String::from_utf8_lossy(output);
        let text = text.trim();
        self.credential
            .as_ref()
            .map_or_else(|| text.to_owned(), |credential| credential.redact(text))
    }

    /// Runs a git command that talks to the remote, and stops it — with every process it
    /// started — once it has run for the network bound. A remote that stops answering would
    /// otherwise hold the call, and the tree lock above it, for as long as the connection
    /// stays open.
    fn call_remote(
        &self,
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> Result<proc::Output> {
        let timeout = self.network_timeout.unwrap_or(NETWORK_TIMEOUT);
        let mut command = self.command(arguments);
        command.envs(environment.iter().copied());
        proc::run_command(command, "git", &[], timeout)
            .with_context(|| format!("git {}", arguments.join(" ")))
    }

    /// Runs a git command that talks to the remote, within the network bound, and returns its
    /// trimmed standard output.
    fn run_bounded(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Result<String> {
        let output = self.call_remote(arguments, environment)?;
        if !output.success() {
            bail!(
                "git {} failed: {}",
                arguments.join(" "),
                self.reason(output.stdout.as_bytes(), output.stderr.as_bytes())
            );
        }
        Ok(output.stdout.trim().to_owned())
    }

    /// Runs a git command in this repository and returns its trimmed standard output.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be started or exits non-zero.
    pub fn run(&self, arguments: &[&str]) -> Result<String> {
        self.run_with_env(arguments, &[])
    }

    fn run_with_env(&self, arguments: &[&str], environment: &[(&str, &str)]) -> Result<String> {
        let mut command = self.command(arguments);
        command.envs(environment.iter().copied());
        let output = command
            .output()
            .with_context(|| format!("running git {}", arguments.join(" ")))?;
        if !output.status.success() {
            bail!(
                "git {} failed ({}): {}",
                arguments.join(" "),
                output.status,
                self.reason(&output.stdout, &output.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Runs a git command whose answer is its trimmed output, or `None` when it exits with
    /// `absent`, the status that command gives for "there is none".
    fn query(&self, arguments: &[&str], absent: i32) -> Result<Option<String>> {
        self.answer(self.command(arguments), arguments, absent)
    }

    /// [`Repo::query`] for a command already built. Any status but 0 and `absent` — and a git
    /// that could not start or was stopped by a signal, which has no status at all — is an
    /// error, never "there is none".
    fn answer(
        &self,
        mut command: Command,
        arguments: &[&str],
        absent: i32,
    ) -> Result<Option<String>> {
        let output = command
            .output()
            .with_context(|| format!("running git {}", arguments.join(" ")))?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(code) if code == absent => Ok(None),
            _ => bail!(
                "git {} failed ({}): {}",
                arguments.join(" "),
                output.status,
                self.reason(&output.stdout, &output.stderr)
            ),
        }
    }

    /// Why a git command failed, as it said it. git prints some refusals — "nothing to
    /// commit" among them — on standard output, so a failure with nothing on standard error
    /// is told by what it printed there instead of with an empty reason.
    fn reason(&self, stdout: &[u8], stderr: &[u8]) -> String {
        if stderr.iter().all(u8::is_ascii_whitespace) {
            self.said(stdout)
        } else {
            self.said(stderr)
        }
    }

    /// One git command in this repository.
    ///
    /// Every path `ctx` hands git is a name, never a pattern: a record path comes from a
    /// caller, and with pathspec magic on, `decisions/*.md` would name every record in the
    /// directory and `:(top)…` would name something else again.
    ///
    /// git starts in a process group of its own, as a call with a time limit does
    /// ([`crate::proc`]). A Ctrl-C to a `ctx serve` running in a terminal reaches the server's
    /// process group; in it, a fast-forward or a checkout could stop part way and leave the tree
    /// half written. Out of it, git finishes, and the server's graceful stop waits for it.
    ///
    /// Automatic maintenance runs in the foreground, not detached. Detached, it goes on after
    /// `ctx`'s own git has returned and the tree lock is free, holding `packed-refs.lock` and
    /// ref locks: git 2.47 packs refs and expires reflogs inside the detached process, so the
    /// next git call `ctx` makes can fail on those locks, and a health check in that window
    /// reads the clone as wedged. In the foreground it finishes inside this call, under the
    /// tree lock. That costs this call whatever the maintenance costs — on git 2.56 the whole
    /// of it, repack included — which is why the one call with a time limit, the fetch, asks
    /// for no maintenance at all ([`Repo::fetch`]).
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&self.root)
            .args(["-c", "maintenance.autoDetach=false"])
            .args(["-c", "gc.autoDetach=false"])
            .args(arguments)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "true")
            .process_group(0);
        if let Some(credential) = &self.credential {
            credential.apply(&mut command);
        }
        command
    }
}

/// What a push did.
#[derive(Debug)]
pub enum Push {
    Pushed,
    /// The remote moved on; the message git printed.
    Rejected(String),
    /// The push did not end cleanly and the remote could not be asked whether it landed;
    /// why.
    Unknown(String),
    /// The push failed on the remote's side or was stopped at its time limit, and the remote,
    /// asked afterwards, does not hold the commit and has not moved on; why. The remote did not
    /// hold the push when asked, so the same push may land when it is made again.
    RemoteFailed(String),
}

/// What [`try_hold_clone`] found.
pub enum Holding {
    /// The clone is this command's while the file it holds is open. `None` inside it when
    /// there is no clone at that path yet: nothing can be running in one that is not there.
    Took(Option<std::fs::File>),
    /// Another command that owns a clone holds it; what it is, `serve` or `fetch`.
    Taken(String),
}

/// Takes the clone at `root` for a command that owns it, `kind`, and holds it while the file
/// it returns is open ([`Repo::hold_as_the_owner`]).
///
/// # Errors
///
/// Returns an error when the lock cannot be opened or taken for any reason but another
/// command holding it, which is [`Holding::Taken`].
pub fn try_hold_clone(root: &Path, kind: &str) -> Result<Holding> {
    // A path that holds no clone, or none yet: `clone_when_empty` makes one, and the caller
    // takes it then. `Repo::open_optional` wants a directory git can read.
    if !root.join(".git").exists() {
        return Ok(Holding::Took(None));
    }
    let Some(repo) = Repo::open_optional(root)? else {
        return Ok(Holding::Took(None));
    };
    match repo.hold_as_the_owner(kind) {
        Ok(file) => Ok(Holding::Took(Some(file))),
        Err(error) => match error.downcast::<Held>() {
            Ok(held) => Ok(Holding::Taken(held.holder)),
            Err(error) => Err(error),
        },
    }
}

/// Clones `CTX_MEMORY_REMOTE` into `root` when that path holds no tree yet, and, for the
/// command that owns the clone, brings an existing one up to the remote.
///
/// The server and the fetch job start from an empty container filesystem, so both call this
/// before they load a tree. With no `CTX_MEMORY_REMOTE` set, a local tree is left alone.
///
/// `owns_clone` says whether the caller is one of those two, each starting alone in a
/// container of its own, so that nothing else is running in the clone. Only such a caller
/// touches a clone that is already there:
///
/// - A clone `ctx` made is put back the way the remote has it. Whatever a stopped copy left in
///   it is nobody's work, and a pull would refuse to run over it. That includes the lock file
///   of a git the copy was killed in, which would fail the reset, so the lock files go first
///   ([`Repo::remove_stale_locks`]), one line on standard error each.
/// - Any other tree is somebody's, and is only fast-forwarded.
///
/// Every other command may run beside a server or a fetch job — `docker exec <server> ctx
/// search` does, since the container carries both variables — so it leaves an existing clone
/// exactly as it stands: a lock there may be a running git's, and a reset would throw away a
/// write in flight. It reads the tree as the owner last left it. It still clones into an empty
/// directory, which has nothing to lose.
///
/// The graph repository is private, so the clone and the pull carry a read credential
/// ([`credential_for`]): the token of the remote's owner from the token secret
/// `CTX_SECRET_GITHUB_TOKENS` names, or one minted from the app key the environment names. There
/// is no tree yet, so no `[credentials]` table is read here: a container names its app key with
/// `CTX_SECRET_GITHUB_APP`, `CTX_CREDENTIAL_GITHUB_APP_FILE` or `CTX_CREDENTIAL_GITHUB_APP`.
///
/// # Errors
///
/// Returns an error when the clone fails, when `root` holds files that are not a clone of the
/// remote, when the token secret cannot be read or holds no token for the remote's owner, or
/// when the `github_app` credential is named but cannot be read or parsed.
pub fn clone_when_empty(root: &Path, owns_clone: bool) -> Result<()> {
    let Some(remote) = std::env::var_os(REMOTE_ENV) else {
        return Ok(());
    };
    let remote = remote
        .to_str()
        .ok_or_else(|| anyhow!("{REMOTE_ENV} is not valid UTF-8"))?
        .to_owned();
    let credentials = credentials::Config::new();
    if root.join(".git").exists() {
        if !owns_clone {
            return Ok(());
        }
        let repo = Repo::open_with_credential(root, &credentials, Access::Read)?;
        if repo.cloned_by_ctx() {
            for lock in repo.remove_stale_locks()? {
                eprintln!(
                    "ctx: removed {}, a lock file a stopped git left in the clone",
                    lock.display()
                );
            }
            return repo.reset_to_remote();
        }
        return repo.pull_ff_only();
    }
    if root.exists() && root.read_dir()?.next().is_some() {
        bail!(
            "{} is not a clone of {remote} and is not empty",
            root.display()
        );
    }
    let parent = root
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", root.display()))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let credential = credential_for(&remote, &credentials, Access::Read)?;
    clone_into(&remote, root, credential.as_ref(), CLONE_TIMEOUT)
}

/// Clones `remote` into `root`, marks the clone as `ctx`'s own, and checks out its files.
///
/// Only the clone itself talks to the remote, so only it is bounded, by `timeout`, and it
/// checks out nothing (`--no-checkout`). The mark is written next, and the checkout runs
/// after it with no limit, as local work does: a checkout stopped part way leaves a clone that
/// is marked as `ctx`'s own, which the next start puts back the way the remote has it
/// ([`clone_when_empty`]), where an unmarked one would read as a person's tree and stop it.
fn clone_into(
    remote: &str,
    root: &Path,
    credential: Option<&Credential>,
    timeout: Duration,
) -> Result<()> {
    let mut command = Command::new("git");
    command
        .arg("clone")
        .arg("--quiet")
        .arg("--no-checkout")
        .arg(remote)
        .arg(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true");
    if let Some(credential) = credential {
        credential.apply(&mut command);
    }
    let output = proc::run_command(command, "git", &[], timeout)
        .with_context(|| format!("cloning {remote}"))?;
    if !output.success() {
        let stderr = output.stderr.trim();
        let stderr =
            credential.map_or_else(|| stderr.to_owned(), |credential| credential.redact(stderr));
        bail!("cloning {remote} into {} failed: {stderr}", root.display());
    }
    let mark = root.join(".git").join(CLONE_MARK);
    std::fs::write(&mark, remote).with_context(|| format!("writing {}", mark.display()))?;
    let repo = Repo::open(root)?;
    // An empty remote's clone has no commit to check out.
    // `rev-parse --verify --quiet` exits 1 only when HEAD names no commit; any other failure
    // is an error, never "the remote is empty".
    if repo
        .query(&["rev-parse", "--verify", "--quiet", "HEAD"], 1)?
        .is_some()
    {
        repo.run(&["reset", "--hard", "--quiet"])
            .with_context(|| format!("checking out the clone of {remote}"))?;
    }
    Ok(())
}

mod push_failure;

#[cfg(test)]
mod tests;
