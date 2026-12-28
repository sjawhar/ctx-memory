//! Loaded command context shared by built-in commands and external plugins.

use std::cell::{OnceCell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context as _, Result};

use crate::cli::GlobalArgs;
use crate::config::{data_dir, locate_tree, state_base, DataDir, StateDir, TreeConfig, UserConfig};
use crate::embed::{CachedEmbedder, Embedder, Embedding};
use crate::index::{Index, Unembedded};
use crate::pointer::Schemes;
use crate::tree::Tree;

pub struct Context {
    pub config: TreeConfig,
    pub tree: Tree,
    pub json: bool,
    user: UserConfig,
    /// The directory the caller named to keep this tree's state under, when it named one rather
    /// than leaving it to the user configuration and the environment. [`Context::reopen`] keeps
    /// it.
    state_base: Option<PathBuf>,
    state: OnceCell<StateDir>,
    data: OnceCell<DataDir>,
    index: OnceCell<Index>,
    embedding: OnceCell<Embedding>,
    citations: Citations,
}

/// What the record index needs of this tree's citations, each read once for this tree. A write
/// or a pull that changes the tree loads a new context, which reads them again.
struct Citations {
    /// Each record's citations, by its place among the tree's records.
    by_record: Vec<OnceCell<BTreeSet<String>>>,
    /// Every record's citations together.
    all: OnceCell<BTreeSet<String>>,
    /// Each record's whole text's SHA-256 digest, by its place among the tree's records.
    digests: OnceCell<Vec<[u8; 32]>>,
    /// The indexes, by file, that hold whole every message this tree cites.
    held: RefCell<BTreeSet<PathBuf>>,
}

impl Citations {
    fn of(tree: &Tree) -> Self {
        Self {
            by_record: tree.docs.iter().map(|_| OnceCell::new()).collect(),
            all: OnceCell::new(),
            digests: OnceCell::new(),
            held: RefCell::new(BTreeSet::new()),
        }
    }
}

/// Counts the records whose citations a context reads, over every context since the last reset,
/// so a test sees which loads read citations and which read none.
#[cfg(test)]
pub(crate) mod citation_probe {
    use std::cell::Cell;

    thread_local! {
        static READ: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn reset() {
        READ.with(|read| read.set(0));
    }

    pub(crate) fn read() -> usize {
        READ.with(Cell::get)
    }

    pub(super) fn count() {
        READ.with(|read| read.set(read.get() + 1));
    }
}

impl Context {
    /// Loads the selected tree and configuration for a built-in command.
    ///
    /// # Errors
    ///
    /// Returns an error when user configuration, tree location, tree configuration, or the tree
    /// itself cannot be loaded.
    pub fn load(global: &GlobalArgs) -> Result<Self> {
        let user = UserConfig::load()?;
        let cwd = std::env::current_dir().context("reading the current directory")?;
        let root = locate_tree(global.memory.as_deref(), &cwd, &user)?;
        Self::load_at(&root, global.json, user, None)
    }

    /// Loads a tree from an explicit root, as `ctx serve` does for the clone it answers from.
    ///
    /// # Errors
    ///
    /// Returns an error when user configuration, tree configuration, or the tree cannot be
    /// loaded.
    pub fn open(root: &std::path::Path) -> Result<Self> {
        let user = UserConfig::load()?;
        Self::load_at(root, false, user, None)
    }

    /// Loads a tree from `root` with its state under `state_base` and the default user
    /// configuration, so a test reads and writes neither the user's state nor their configuration.
    #[cfg(test)]
    pub(crate) fn open_isolated(
        root: &std::path::Path,
        state_base: &std::path::Path,
    ) -> Result<Self> {
        Self::load_at(
            root,
            false,
            UserConfig::default(),
            Some(state_base.to_path_buf()),
        )
    }

    fn load_at(
        root: &std::path::Path,
        json: bool,
        user: UserConfig,
        state_base: Option<PathBuf>,
    ) -> Result<Self> {
        let config = TreeConfig::load(root)?;
        let tree = Tree::load(root, &config)?;
        let state = OnceCell::new();
        if let Some(state_base) = &state_base {
            let id = config
                .id
                .as_deref()
                .ok_or_else(|| anyhow!("ctx.toml id is required to resolve plugin state"))?;
            state
                .set(StateDir::new(state_base.join(id)))
                .map_err(|_| anyhow!("plugin state directory was not retained"))?;
        }
        let citations = Citations::of(&tree);
        Ok(Self {
            config,
            tree,
            json,
            user,
            state_base,
            state,
            data: OnceCell::new(),
            index: OnceCell::new(),
            embedding: OnceCell::new(),
            citations,
        })
    }

    /// This tree read again from its root as it was opened: with the same user configuration,
    /// output format and state base. A server reloads its tree this way after a write, a pull or
    /// a recovery, so the tree it serves after keeps the state directory it was started with.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree configuration or the tree cannot be loaded.
    pub fn reopen(&self) -> Result<Self> {
        Self::load_at(
            &self.tree.root,
            self.json,
            self.user.clone(),
            self.state_base.clone(),
        )
    }

    /// Puts this tree, read again ([`Context::reopen`]), in its own place ([`Context::replace`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the tree configuration or the tree cannot be loaded; this context
    /// is then left as it was.
    pub fn reload(&mut self) -> Result<()> {
        let next = self.reopen()?;
        self.replace(next);
        Ok(())
    }

    /// Returns this tree's full-text index, building it on first use.
    ///
    /// One process keeps one index: `ctx serve` answers every search from it.
    ///
    /// # Errors
    ///
    /// Returns an error when the index cannot be built.
    pub fn index(&self) -> Result<&Index> {
        if let Some(index) = self.index.get() {
            return Ok(index);
        }
        let index = Index::build(&self.tree, self.embedding()?)?;
        self.index
            .set(index)
            .map_err(|_| anyhow!("index was initialized concurrently"))?;
        self.index
            .get()
            .ok_or_else(|| anyhow!("index was not retained"))
    }

    /// Every pointer the record at `place` among this tree's records cites, with the thread each
    /// names, as `ctx cite verify` finds them in a record's whole text
    /// ([`crate::delta::cited_pointers`]), read once for this tree. `schemes` are this tree's
    /// configured schemes, the same on every call.
    pub(crate) fn cited_by_record(&self, place: usize, schemes: &Schemes) -> &BTreeSet<String> {
        static NONE: BTreeSet<String> = BTreeSet::new();
        match (
            self.citations.by_record.get(place),
            self.tree.docs.get(place),
        ) {
            (Some(cited), Some(document)) => cited.get_or_init(|| {
                #[cfg(test)]
                citation_probe::count();
                crate::delta::cited_pointers(&document.raw, schemes)
            }),
            _ => &NONE,
        }
    }

    /// Every pointer a record of this tree cites, with the thread each names: what the record
    /// index holds whole besides what the eligibility rule keeps ([`crate::store::Keep`]).
    pub(crate) fn cited(&self, schemes: &Schemes) -> &BTreeSet<String> {
        self.citations.all.get_or_init(|| {
            (0..self.tree.docs.len())
                .flat_map(|place| self.cited_by_record(place, schemes).iter().cloned())
                .collect()
        })
    }

    /// The SHA-256 digest of each record's whole text, by its place among this tree's records:
    /// what tells the record index which records changed since it last held their citations
    /// whole.
    pub(crate) fn record_digests(&self) -> &[[u8; 32]] {
        use sha2::{Digest as _, Sha256};
        self.citations.digests.get_or_init(|| {
            self.tree
                .docs
                .iter()
                .map(|document| Sha256::digest(document.raw.as_bytes()).into())
                .collect()
        })
    }

    /// Whether the index whose file is `store` was found holding whole every message this tree
    /// cites ([`Context::note_citations_held`]).
    pub(crate) fn citations_held(&self, store: &Path) -> bool {
        self.citations.held.borrow().contains(store)
    }

    /// Notes that the index whose file is `store` holds whole every message this tree cites, so
    /// a later load of it with this tree has nothing to check.
    pub(crate) fn note_citations_held(&self, store: &Path) {
        self.citations.held.borrow_mut().insert(store.to_path_buf());
    }

    /// Puts `next` in this context's place, with the search index this context built brought to
    /// `next`'s tree ([`Index::carry`]), so a write or a pull that reloads the tree leaves the next
    /// search an index that has changed only where the tree did. Without it the next search built
    /// the whole index again, reading every record and every cached vector, while it held the
    /// server's tree. An index that cannot be carried is dropped, and the next search builds one.
    pub fn replace(&mut self, next: Self) {
        let Self {
            tree: old_tree,
            index,
            ..
        } = std::mem::replace(self, next);
        let Some(index) = index.into_inner() else {
            return;
        };
        if self.index.get().is_some() {
            return;
        }
        match index.carry(&old_tree, &self.tree) {
            Ok(index) => {
                let _ = self.index.set(index);
            }
            Err(error) => eprintln!("keeping the search index across a reload: {error:#}"),
        }
    }

    /// A record the search index has no vector for, none of `but` ([`Index::unembedded`]); `None`
    /// when there is none, or when the index is not built.
    pub(crate) fn unembedded(&self, but: &BTreeSet<PathBuf>) -> Option<Unembedded> {
        self.index.get()?.unembedded(&self.tree, but)
    }

    /// Gives the search index the vector of the record `made` was of ([`Index::embedded`]).
    pub(crate) fn embedded(&mut self, made: &Unembedded, vector: Vec<f32>) {
        if let Some(index) = self.index.get_mut() {
            index.embedded(&self.tree, made, vector);
        }
    }

    /// Makes `embedding` this tree's, so a test needs no model.
    #[cfg(test)]
    pub(crate) fn embed_with(&self, embedding: Embedding) -> Result<()> {
        self.embedding
            .set(embedding)
            .map_err(|_| anyhow!("the embedder was already resolved"))
    }

    /// Returns this tree's embedder for meaning search, building it on first use.
    ///
    /// Meaning search is on when `CTX_EMBED_MODEL`, `GOOGLE_CLOUD_PROJECT` and
    /// `GOOGLE_CLOUD_LOCATION` are all set; otherwise `ctx` matches by text alone. The vectors
    /// are cached under the data directory, so one process embeds each record once.
    ///
    /// # Errors
    ///
    /// Returns an error when the data directory cannot be resolved.
    pub fn embedding(&self) -> Result<&Embedding> {
        if let Some(embedding) = self.embedding.get() {
            return Ok(embedding);
        }
        let resolved = self.resolve_embedding()?;
        self.embedding
            .set(resolved)
            .map_err(|_| anyhow!("embedding was initialized concurrently"))?;
        self.embedding
            .get()
            .ok_or_else(|| anyhow!("embedding was not retained"))
    }

    fn resolve_embedding(&self) -> Result<Embedding> {
        let Some(model) = std::env::var_os("CTX_EMBED_MODEL") else {
            return Ok(Embedding::Off);
        };
        let model = model
            .to_str()
            .ok_or_else(|| anyhow!("CTX_EMBED_MODEL is not valid UTF-8"))?;
        if model.is_empty() {
            return Ok(Embedding::Off);
        }
        // A configured model with no project or region is a misconfiguration, not meaning
        // search; `ctx` keeps matching by text rather than refusing to answer.
        let Ok(vertex) = Embedder::vertex(model) else {
            return Ok(Embedding::Off);
        };
        let cache = self.data()?.embeddings();
        let embedder = CachedEmbedder::new(Arc::new(vertex), cache);
        Ok(Embedding::Ready(Arc::new(embedder)))
    }

    /// Resolves the state directory for this tree.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree has no identifier or no state base can be resolved.
    pub fn state(&self) -> Result<&StateDir> {
        if let Some(state) = self.state.get() {
            return Ok(state);
        }
        let id = self
            .config
            .id
            .as_deref()
            .ok_or_else(|| anyhow!("ctx.toml id is required to resolve state"))?;
        let state = StateDir::new(state_base(&self.user)?.join(id));
        self.state
            .set(state)
            .map_err(|_| anyhow!("state directory was initialized concurrently"))?;
        self.state
            .get()
            .ok_or_else(|| anyhow!("state directory was not retained"))
    }

    /// Resolves the directory holding this tree's fetch windows and cursors.
    ///
    /// It is the configured `data_dir` when one is set, and otherwise the state directory, so a
    /// tree with no configuration keeps every file in one place.
    ///
    /// # Errors
    ///
    /// Returns an error when no `data_dir` is configured and the state directory cannot be
    /// resolved.
    pub fn data(&self) -> Result<&DataDir> {
        if let Some(data) = self.data.get() {
            return Ok(data);
        }
        let root = match data_dir(&self.config) {
            Some(root) => root,
            None => self.state()?.root().to_path_buf(),
        };
        self.data
            .set(DataDir::new(root))
            .map_err(|_| anyhow!("data directory was initialized concurrently"))?;
        self.data
            .get()
            .ok_or_else(|| anyhow!("data directory was not retained"))
    }

    /// Loads a context passed from a `ctx` external subcommand invocation.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent did not supply a tree or uses an incompatible version.
    pub fn from_plugin_env() -> Result<Self> {
        let root = std::env::var_os("CTX_MEMORY")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("CTX_MEMORY is not set"))?;
        validate_parent_version()?;
        let user = UserConfig::load()?;
        let json = std::env::var_os("CTX_JSON").is_some_and(|value| value == "1");
        let state_base = std::env::var_os("CTX_STATE_DIR").map(PathBuf::from);
        Self::load_at(&root, json, user, state_base)
    }
}

fn validate_parent_version() -> Result<()> {
    let parent = std::env::var("CTX_VERSION").context("CTX_VERSION is not set")?;
    let expected = env!("CARGO_PKG_VERSION");
    if major_minor(&parent)? != major_minor(expected)? {
        bail!(
            "CTX_VERSION {parent} is incompatible with ctx-memory {expected}; major.minor must match"
        );
    }
    Ok(())
}

fn major_minor(version: &str) -> Result<(&str, &str)> {
    let mut components = version.split('.');
    let major = components
        .next()
        .filter(|component| !component.is_empty())
        .ok_or_else(|| anyhow!("CTX_VERSION must include major.minor"))?;
    let minor = components
        .next()
        .filter(|component| !component.is_empty())
        .ok_or_else(|| anyhow!("CTX_VERSION must include major.minor"))?;
    Ok((major, minor))
}

#[cfg(test)]
mod tests {
    use std::cell::OnceCell;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{anyhow, Context as _, Result};

    use crate::config::{TreeConfig, UserConfig};
    use crate::tree::Tree;

    use super::Context;

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> Result<PathBuf> {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-context-test-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(root)
    }

    #[test]
    fn state_requires_a_tree_identifier() -> Result<()> {
        let root = scratch()?;
        let config = TreeConfig::default();
        let tree = Tree::load(&root, &config)?;
        let citations = super::Citations::of(&tree);
        let context = Context {
            config,
            tree,
            json: false,
            user: UserConfig::default(),
            state_base: None,
            state: OnceCell::new(),
            data: OnceCell::new(),
            index: OnceCell::new(),
            embedding: OnceCell::new(),
            citations,
        };

        let result = context.state();
        std::fs::remove_dir_all(&root)?;

        let error = result
            .err()
            .context("state resolved without a tree identifier")?;
        assert!(format!("{error:#}").contains("ctx.toml"));
        Ok(())
    }

    #[test]
    fn supplied_plugin_state_base_is_appended_with_the_tree_identifier() -> Result<()> {
        let root = scratch()?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
        let state_base = PathBuf::from("/var/state/ctx");
        let context = Context::load_at(
            &root,
            false,
            UserConfig::default(),
            Some(state_base.clone()),
        )?;

        assert_eq!(context.state()?.root(), state_base.join("example"));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn plugin_environment_appends_the_tree_identifier_to_the_state_base() -> Result<()> {
        if !crate::test_environment::isolate()? {
            return Ok(());
        }
        let root = scratch()?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
        let state_base = root.join("state-base");
        let config_home = root.join("config-home");
        let previous_memory = std::env::var_os("CTX_MEMORY");
        let previous_state = std::env::var_os("CTX_STATE_DIR");
        let previous_version = std::env::var_os("CTX_VERSION");
        let previous_config_home = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("CTX_MEMORY", &root);
        std::env::set_var("CTX_STATE_DIR", &state_base);
        std::env::set_var("CTX_VERSION", env!("CARGO_PKG_VERSION"));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);

        let state = Context::from_plugin_env()
            .and_then(|context| context.state().map(|state| state.root().to_path_buf()));

        restore_environment("CTX_MEMORY", previous_memory);
        restore_environment("CTX_STATE_DIR", previous_state);
        restore_environment("CTX_VERSION", previous_version);
        restore_environment("XDG_CONFIG_HOME", previous_config_home);
        std::fs::remove_dir_all(&root)?;

        assert_eq!(state?, state_base.join("example"));
        Ok(())
    }

    /// The socket's private directory is removed on return, error and unwind.
    struct DescendantSocket(PathBuf);

    impl Drop for DescendantSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Accepts the output-holding descendant and releases it when asked. The limit is only a
    /// hang guard: the result says whether the child was reported before the descendant left.
    fn hold_descendant(
        listener: &std::os::unix::net::UnixListener,
        connected: &std::sync::mpsc::Sender<()>,
        release: &std::sync::mpsc::Receiver<()>,
    ) -> Result<(bool, bool, bool)> {
        use std::io::Read as _;

        listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    anyhow::ensure!(
                        std::time::Instant::now() < deadline,
                        "the output-holding descendant did not connect"
                    );
                    match release.try_recv() {
                        Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            anyhow::bail!("the child ended before the descendant connected");
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        };
        connected.send(())?;
        let timely = release
            .recv_timeout(std::time::Duration::from_secs(120))
            .is_ok();
        stream.set_nonblocking(true)?;
        let alive = matches!(
            stream.read(&mut [0_u8; 1]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        );
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let closed = stream.read(&mut [0_u8; 1])? == 0;
        Ok((timely, alive, closed))
    }

    #[test]
    fn a_failed_child_is_reported_even_if_a_descendant_keeps_its_output_open() -> Result<()> {
        use std::io::Read as _;
        use std::os::unix::net::{UnixListener, UnixStream};

        let thread = std::thread::current();
        let name = thread.name().context("test thread has no name")?;
        let mode = std::env::var("CTX_TEST_OUTPUT_DESCENDANT").ok();
        if mode.as_deref() == Some("holder") {
            let socket = std::env::var_os("CTX_TEST_OUTPUT_SOCKET")
                .context("the descendant has no socket")?;
            let mut stream = UnixStream::connect(socket)?;
            let _ = stream.read(&mut [0_u8; 1])?;
            return Ok(());
        }
        if mode.as_deref() == Some("child") {
            let _child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "--include-ignored", "--nocapture", name])
                .env("CTX_TEST_OUTPUT_DESCENDANT", "holder")
                .spawn()?;
            return Err(anyhow!("deliberate failure with a live descendant"));
        }

        let root = DescendantSocket(scratch()?);
        let socket = root.0.join("s");
        let listener = UnixListener::bind(&socket)?;
        let (connected_tx, connected_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let controller =
            std::thread::spawn(move || hold_descendant(&listener, &connected_tx, &release_rx));
        let socket = socket.to_str().context("socket path is not UTF-8")?;
        let answer = crate::test_environment::run_child(
            name,
            &[
                ("CTX_TEST_OUTPUT_DESCENDANT", "child"),
                ("CTX_TEST_OUTPUT_SOCKET", socket),
            ],
            &[],
        );
        let connected = connected_rx.recv_timeout(std::time::Duration::from_secs(120));
        let _ = release_tx.send(());
        let (timely, alive, closed) = controller
            .join()
            .map_err(|_| anyhow!("the descendant controller panicked"))??;
        connected.context("the descendant never connected")?;
        let error = answer.err().context("a failing child was accepted")?;
        assert!(format!("{error:#}").contains("deliberate failure with a live descendant"));
        anyhow::ensure!(
            alive,
            "the descendant exited before its parent was reported"
        );
        anyhow::ensure!(closed, "the descendant did not close its socket");
        anyhow::ensure!(timely, "reporting the child waited for its descendant");
        Ok(())
    }

    fn restore_environment(name: &str, value: Option<std::ffi::OsString>) {
        if let Some(value) = value {
            std::env::set_var(name, value);
        } else {
            std::env::remove_var(name);
        }
    }
}
