//! Tree configuration, user configuration, and state-directory resolution.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;

pub const TREE_CONFIG_FILE: &str = "ctx.toml";
pub const RULES_FILE: &str = "rules.md";

pub type TreeId = String;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreeConfig {
    pub version: u32,
    pub id: Option<TreeId>,
    /// Directory holding the files shared between machines; see `data_dir`.
    pub data_dir: Option<PathBuf>,
    #[serde(default)]
    pub folder_notes: Vec<String>,
    #[serde(default)]
    pub dossier: DossierConfig,
    #[serde(default)]
    pub ingest: IngestConfig,
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    /// The optional program that says what a system the graph does not ingest, such as an
    /// issue tracker, knows about the subjects a window names ([`crate::context_source`]).
    #[serde(default)]
    pub context_source: Option<ContextSourceConfig>,
    /// Where a credential comes from on a machine without Secret Manager.
    #[serde(default)]
    pub credentials: crate::credentials::Config,
    /// How `ctx settle` closes an open record by the state of the items it tracks, and marks a
    /// meeting whose date passed ([`crate::settle`]); with none, it changes nothing.
    #[serde(default)]
    pub settle: Option<SettleConfig>,
}

impl Default for TreeConfig {
    fn default() -> Self {
        Self {
            version: 1,
            id: None,
            data_dir: None,
            folder_notes: Vec::new(),
            dossier: DossierConfig::default(),
            ingest: IngestConfig::default(),
            sources: Vec::new(),
            context_source: None,
            credentials: crate::credentials::Config::new(),
            settle: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DossierConfig {
    #[serde(default)]
    pub vitals: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestConfig {
    #[serde(default = "default_backfill_hours")]
    pub backfill_hours: u32,
    /// Pointer patterns of the messages this tree never ingests ([`crate::exclude`]).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// The most new messages one `ctx pending` answer lists: a page, sized to what one ingest
    /// cycle finishes. A window with more is worked a page at a time, each recorded with
    /// `ctx marker page` ([`crate::marker`]). [`DEFAULT_PAGE_MESSAGES`] unless the tree sets it.
    #[serde(default = "default_page_messages")]
    pub page_messages: usize,
    /// Streams the next fetch reads again from an earlier time, once ([`crate::rewind`]).
    #[serde(default)]
    pub rewind: Vec<crate::rewind::Rewind>,
}

/// The page size of a tree that sets none: what an ingest cycle has been seen to finish well
/// inside its session's time limit, so a large first backfill is worked across cycles rather
/// than started over in each.
pub const DEFAULT_PAGE_MESSAGES: usize = 500;

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            backfill_hours: default_backfill_hours(),
            exclude: Vec::new(),
            page_messages: default_page_messages(),
            rewind: Vec::new(),
        }
    }
}

const fn default_backfill_hours() -> u32 {
    24
}

const fn default_page_messages() -> usize {
    DEFAULT_PAGE_MESSAGES
}

/// `[context_source]` in `ctx.toml`: the program the server runs to read a window's context,
/// and what counts as a subject of a window ([`crate::context_source`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSourceConfig {
    /// The program and its arguments, run with no shell: the first word is looked up on
    /// `PATH`.
    pub command: Vec<String>,
    /// Who may read a window's context: account emails, `@domain` for every account in one
    /// domain, as `--allow-principal` takes them, or a tailnet tag (`tag:<name>`) for a tagged
    /// node `--tailnet-allow-tag` admits. The ingest cycle's own identity, and nobody else's:
    /// what the program answers is for the cycle that handles the window.
    pub callers: Vec<String>,
    /// A regular expression whose every match in a window's messages is a subject, such as
    /// an issue key (`\b[A-Z][A-Z0-9]+-[0-9]+\b`).
    #[serde(default)]
    pub key_pattern: Option<String>,
    /// A web address in a window's messages that starts with one of these is a subject.
    #[serde(default)]
    pub link_prefixes: Vec<String>,
    /// Seconds the program may run, at most and by default
    /// [`crate::context_source::TOTAL_SECONDS`].
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// `[settle]` in `ctx.toml`: the rules by which `ctx settle` changes a record's status
/// ([`crate::settle`]). A type it names no rule for is never changed.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettleConfig {
    /// The people whose records the hourly pass reads: the open records each owns or waits on,
    /// matched as `ctx open --owner` and `--waiting-on` match a name.
    #[serde(default)]
    pub people: Vec<String>,
    /// The item statuses, as the context source answers them, that mean an item is still open:
    /// a record with such an item stays open and is counted left, with no line. A status neither
    /// listed here nor mapped for the record's type is unreadable. `["open"]` when unset; a
    /// status listed here keeps the record open even when a map names it.
    #[serde(default = "default_open")]
    pub open: Vec<String>,
    /// Regular expressions for the subjects that are links to a thing with no state of its own,
    /// such as a file, a tree or a commit. A record is judged on its other subjects, and one with
    /// none left tracks nothing. Each is searched for in the subject, so anchor it to match a whole
    /// path segment. A page under an item, such as a comment, is that item: list none.
    #[serde(default)]
    pub not_items: Vec<String>,
    /// An item status, as the context source answers it, to the status an open commitment
    /// takes once every item it tracks has a status this maps; when its items map to more than
    /// one status, one other than `closed` wins over `closed`.
    #[serde(default)]
    pub commitment: std::collections::BTreeMap<String, String>,
    /// The same for an open question.
    #[serde(default)]
    pub question: std::collections::BTreeMap<String, String>,
    /// The status a meeting still `open` or `scheduled` takes once its date has passed with no
    /// notes or transcript stored for it. It needs `[meetings] transcript_streams` of the tree's
    /// `extract.toml`.
    #[serde(default)]
    pub meeting: Option<MeetingSettle>,
    /// The daily pass's revisit judge ([`crate::settle`]): with it, `--daily` asks the model about
    /// each open record, decided decision past its `revisit_by` and live metric that has newer
    /// evidence, and may close it, track it or add a note. Without it, `--daily` judges as
    /// `--hourly` does. Left out of the rules answer when unset, so a client older than the key
    /// still reads a table that does not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisit: Option<RevisitSettle>,
}

fn default_open() -> Vec<String> {
    vec!["open".to_owned()]
}

/// `meeting` in `[settle]`.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingSettle {
    /// The status a meeting whose date passed takes, such as `unconfirmed`.
    pub date_passed: String,
}

/// `revisit` in `[settle]`.
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RevisitSettle {
    /// The most days after the day of the pass that a `revisit_by` the judge sets may be.
    #[serde(default = "default_revisit_days")]
    pub days: u32,
}

fn default_revisit_days() -> u32 {
    60
}

#[derive(Clone, Debug, Deserialize)]
pub struct SourceConfig {
    pub id: String,
    pub kind: String,
    pub scheme: Option<String>,
    pub discover_field: Option<String>,
    pub timeout_secs: Option<u64>,
    #[serde(flatten)]
    pub settings: toml::Table,
}

/// Returns the pointer scheme assigned to a built-in source kind.
#[must_use]
pub fn default_scheme(kind: &str) -> Option<&'static str> {
    crate::source::builtin_scheme(kind)
}

impl TreeConfig {
    /// Loads the optional configuration at the root of a tree.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing configuration cannot be read, parsed, or validated.
    pub fn load(tree_root: &Path) -> Result<Self> {
        let path = tree_root.join(TREE_CONFIG_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let config: Self =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("validating {}", path.display()))?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("ctx.toml version must be 1, got {}", self.version);
        }
        if let Some(id) = &self.id {
            validate_tree_id(id)?;
        }
        if !self.sources.is_empty() && self.id.is_none() {
            bail!("ctx.toml id is required when sources are configured");
        }

        let mut source_ids = HashSet::new();
        let mut source_schemes = HashMap::new();
        for source in &self.sources {
            validate_source_id(&source.id)?;
            if source.kind.is_empty() {
                bail!("source {} kind must not be empty", source.id);
            }
            let scheme = source
                .scheme
                .as_deref()
                .or_else(|| default_scheme(&source.kind))
                .ok_or_else(|| {
                    anyhow!(
                        "source {} kind {} requires an explicit scheme",
                        source.id,
                        source.kind
                    )
                })?;
            if !source_ids.insert(source.id.as_str()) {
                bail!("source id {} appears more than once", source.id);
            }
            if let Some(other_id) = source_schemes.insert(scheme, source.id.as_str()) {
                bail!(
                    "sources {other_id} and {} share pointer scheme {scheme}",
                    source.id
                );
            }
        }
        crate::exclude::Exclusion::new(&self.ingest.exclude).context("ingest.exclude")?;
        if self.ingest.page_messages == 0 {
            bail!("ingest.page_messages must be at least 1");
        }
        crate::rewind::validate(&self.ingest.rewind, &self.sources)?;
        if let Some(source) = &self.context_source {
            crate::context_source::validate(source).context("context_source")?;
        }
        Ok(())
    }
}

fn validate_tree_id(id: &str) -> Result<()> {
    let mut characters = id.bytes();
    let Some(first) = characters.next() else {
        return Err(anyhow!("ctx.toml id must not be empty"));
    };
    if id.len() > 63
        || !first.is_ascii_lowercase() && !first.is_ascii_digit()
        || !characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == b'-'
        })
    {
        bail!("ctx.toml id must match [a-z0-9][a-z0-9-]{{0,62}}");
    }
    Ok(())
}

fn validate_source_id(id: &str) -> Result<()> {
    let mut characters = id.bytes();
    let Some(first) = characters.next() else {
        bail!("source id {id:?} must match [a-z0-9][a-z0-9_-]{{0,62}}");
    };
    if id.len() > 63
        || !first.is_ascii_lowercase() && !first.is_ascii_digit()
        || !characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == b'-'
                || character == b'_'
        })
    {
        bail!("source id {id:?} must match [a-z0-9][a-z0-9_-]{{0,62}}");
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    pub memory: Option<String>,
    pub state_dir: Option<PathBuf>,
    /// The ctx server this machine reads and writes through, when it has one.
    pub server: Option<String>,
}

impl UserConfig {
    /// Loads configuration from the conventional XDG user configuration path.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing configuration cannot be read or parsed.
    pub fn load() -> Result<Self> {
        user_config_path().map_or_else(|| Ok(Self::default()), |path| Self::load_from(&path))
    }

    /// Loads a specific user configuration file. A missing file has no configured values.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing configuration cannot be read or parsed.
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

fn user_config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|directory| directory.join("ctx").join("config.toml"))
}

/// Locates a tree from command-line configuration, the current directory, or user configuration.
///
/// # Errors
///
/// Returns an error when no configured tree can be located.
pub fn locate_tree(cli: Option<&Path>, cwd: &Path, user: &UserConfig) -> Result<PathBuf> {
    if let Some(root) = cli {
        return Ok(root.to_path_buf());
    }
    if let Some(root) = cwd
        .ancestors()
        .find(|ancestor| ancestor.join(TREE_CONFIG_FILE).is_file())
    {
        return Ok(root.to_path_buf());
    }
    if let Some(memory) = &user.memory {
        return Ok(expand_home(memory));
    }
    bail!(
        "could not locate a tree; provide --memory (or CTX_MEMORY), run from an ancestor containing ctx.toml, or set memory in user config"
    )
}

/// `~/` at the start of `path` names the directory `HOME` holds; any other path is kept as
/// written, and so is a `~/` path when `HOME` is not set.
pub(crate) fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// Resolves the base directory that holds per-tree state.
///
/// # Errors
///
/// Returns an error when no state-directory location is available.
pub fn state_base(user: &UserConfig) -> Result<PathBuf> {
    let state_dir = std::env::var("CTX_STATE_DIR").ok();
    let xdg_state_home = std::env::var("XDG_STATE_HOME").ok();
    let home = std::env::var("HOME").ok();
    let mut environment = Vec::new();
    if let Some(value) = state_dir.as_deref() {
        environment.push(("CTX_STATE_DIR", value));
    }
    if let Some(value) = xdg_state_home.as_deref() {
        environment.push(("XDG_STATE_HOME", value));
    }
    if let Some(value) = home.as_deref() {
        environment.push(("HOME", value));
    }
    state_base_from(&environment, user)
}

/// Pure state-base resolution over explicit environment values.
///
/// # Errors
///
/// Returns an error when no state-directory location is available.
pub fn state_base_from(environment: &[(&str, &str)], user: &UserConfig) -> Result<PathBuf> {
    if let Some(path) = environment
        .iter()
        .find_map(|(name, value)| (*name == "CTX_STATE_DIR").then_some(*value))
    {
        return Ok(PathBuf::from(path));
    }
    if let Some(path) = &user.state_dir {
        return Ok(path.clone());
    }
    if let Some(path) = environment
        .iter()
        .find_map(|(name, value)| (*name == "XDG_STATE_HOME").then_some(*value))
    {
        return Ok(PathBuf::from(path).join("ctx"));
    }
    if let Some(path) = environment
        .iter()
        .find_map(|(name, value)| (*name == "HOME").then_some(*value))
    {
        return Ok(PathBuf::from(path).join(".local").join("state").join("ctx"));
    }
    bail!(
        "cannot resolve a state directory; set CTX_STATE_DIR, state_dir in user config, XDG_STATE_HOME, or HOME"
    )
}

#[derive(Clone, Debug)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn store(&self) -> PathBuf {
        self.root.join("store.sqlite3")
    }

    #[must_use]
    pub fn fetch_lock(&self) -> PathBuf {
        self.root.join("fetch.lock")
    }

    /// This machine's working copy of the fetch index ([`crate::fetch_index`]), which a fetch
    /// copies from the share when it starts.
    #[must_use]
    pub fn fetch_index(&self) -> PathBuf {
        self.root.join("fetch-index.sqlite3")
    }

    /// The records live resolution obtained on this machine, which a rebuild replays.
    #[must_use]
    pub fn resolved(&self) -> PathBuf {
        self.root.join("resolved")
    }

    #[must_use]
    pub fn source_state(&self, source_id: &str) -> PathBuf {
        self.root.join("sources").join(source_id)
    }
}

/// Returns the configured directory for the files shared between machines.
///
/// `CTX_DATA_DIR` wins over `data_dir` in `ctx.toml`. When neither is set the caller keeps its
/// own default, which is the tree's state directory.
#[must_use]
pub fn data_dir(config: &TreeConfig) -> Option<PathBuf> {
    data_dir_from(std::env::var_os("CTX_DATA_DIR").map(PathBuf::from), config)
}

/// Pure data-directory resolution over an explicit `CTX_DATA_DIR` value.
#[must_use]
pub fn data_dir_from(environment: Option<PathBuf>, config: &TreeConfig) -> Option<PathBuf> {
    environment.or_else(|| config.data_dir.clone())
}

/// The directory holding fetch windows, cursors, and the other files shared between machines.
#[derive(Clone, Debug)]
pub struct DataDir {
    root: PathBuf,
}

impl DataDir {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn windows(&self) -> PathBuf {
        self.root.join("windows")
    }

    #[must_use]
    pub fn cursors(&self) -> PathBuf {
        self.root.join("cursors.json")
    }

    /// Where each source's backfill starts while an earlier fetch's read of it is not stored
    /// ([`crate::backfill`]).
    #[must_use]
    pub fn backfill(&self) -> PathBuf {
        self.root.join("backfill.json")
    }

    /// The rewinds fetches applied, each with the window that applied it ([`crate::rewind`]).
    #[must_use]
    pub fn rewinds(&self) -> PathBuf {
        self.root.join("rewinds.json")
    }

    /// The end of the newest window in which each source's streams read to their end
    /// ([`crate::lag`]).
    #[must_use]
    pub fn lag(&self) -> PathBuf {
        self.root.join("lag.json")
    }

    /// The origin windows `ctx fetch --replay` has replayed of the cohort file named `cohort`
    /// ([`crate::replay`]).
    #[must_use]
    pub fn replay(&self, cohort: &str) -> PathBuf {
        self.root.join("replay").join(format!("{cohort}.json"))
    }

    #[must_use]
    pub fn marker(&self) -> PathBuf {
        self.root.join("marker.json")
    }

    /// How far the agent has worked the window after the marker, a page at a time
    /// ([`crate::marker::Page`]).
    #[must_use]
    pub fn marker_page(&self) -> PathBuf {
        self.root.join("marker-page.json")
    }

    /// The thread ledger: one entry per thread, beside the marker ([`crate::ledger`]).
    #[must_use]
    pub fn thread_ledger(&self) -> PathBuf {
        self.root.join("threads").join("ledger")
    }

    /// The fetch index a fetch keeps between runs ([`crate::fetch_index`]).
    #[must_use]
    pub fn fetch_index(&self) -> PathBuf {
        self.root.join("fetch-index").join("index.sqlite3")
    }

    /// The directory holding cached embedding vectors, one file per content hash (C1).
    #[must_use]
    pub fn embeddings(&self) -> PathBuf {
        self.root.join("embeddings")
    }

    #[must_use]
    pub fn sources(&self) -> PathBuf {
        self.root.join("sources.json")
    }

    /// What a source must keep between fetches, such as the Slack threads whose parent is older
    /// than the window being fetched. A fetch reaches that material only through this file, so
    /// it travels with the windows instead of staying on the machine that fetched last.
    #[must_use]
    pub fn source_state(&self, source_id: &str) -> PathBuf {
        self.source_states().join(source_id)
    }

    /// `<data_dir>/sources`, beneath which each source keeps its state ([`Self::source_state`]).
    #[must_use]
    pub fn source_states(&self) -> PathBuf {
        self.root.join("sources")
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{Context as _, Result};

    use super::{
        data_dir_from, locate_tree, state_base_from, DataDir, StateDir, TreeConfig, UserConfig,
        DEFAULT_PAGE_MESSAGES,
    };

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> Result<PathBuf> {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-config-test-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(root)
    }

    fn remove_scratch(path: &Path) -> Result<()> {
        std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    }

    #[test]
    fn memory_key_of_the_wrong_type_is_an_error() -> Result<()> {
        let dir = scratch()?;
        std::fs::create_dir_all(dir.join("ctx"))?;
        let config_path = dir.join("ctx/config.toml");
        std::fs::write(&config_path, "memory = 1\n")?;

        let result = UserConfig::load_from(&config_path);
        remove_scratch(&dir)?;

        let error = result.err().context("integer memory unexpectedly loaded")?;
        assert!(format!("{error:#}").contains("memory"));
        Ok(())
    }

    #[test]
    fn locate_tree_has_no_implicit_memory_default() -> Result<()> {
        let cwd = scratch()?;
        std::fs::create_dir_all(cwd.join("memory"))?;

        let result = locate_tree(None, &cwd, &UserConfig::default());
        remove_scratch(&cwd)?;

        let error = result
            .err()
            .context("implicit memory directory was selected")?;
        assert!(format!("{error:#}").contains("ctx.toml"));
        Ok(())
    }

    #[test]
    fn locate_tree_finds_the_nearest_ctx_toml_ancestor() -> Result<()> {
        let root = scratch()?;
        std::fs::write(root.join("ctx.toml"), "version = 1\n")?;
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested)?;

        let found = locate_tree(None, &nested, &UserConfig::default())?;
        remove_scratch(&root)?;

        assert_eq!(found, root);
        Ok(())
    }

    #[test]
    fn unknown_tree_config_keys_are_errors() -> Result<()> {
        let root = scratch()?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nbogus = true\n")?;

        let result = TreeConfig::load(&root);
        remove_scratch(&root)?;

        assert!(result.is_err());
        Ok(())
    }

    /// `[settle]` is a table of its own: a tree that sets it as the settle pass reads it loads,
    /// and a key inside it the table does not know is an error that names the key, as an
    /// unknown key of the file is, so a misspelt rule is never read as no rule.
    #[test]
    fn settle_is_a_table_whose_unknown_keys_are_errors() -> Result<()> {
        let root = scratch()?;
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[settle]\npeople = [\"Ada Lovelace\"]\n\
             commitment = { merged = \"completed\", done = \"completed\", closed = \"closed\" }\n\
             question = { answered = \"answered\", resolved = \"closed\" }\n\
             meeting = { date_passed = \"unconfirmed\" }\n",
        )?;
        let set = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[settle]\npeople = [\"Ada Lovelace\"]\ndecision = { done = \"closed\" }\n",
        )?;
        let unknown = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[settle]\nmeeting = { date_passed = \"unconfirmed\", held = \"closed\" }\n",
        )?;
        let unknown_in_meeting = TreeConfig::load(&root);
        remove_scratch(&root)?;

        set?;
        let error = unknown.err().context("an unknown [settle] key loaded")?;
        assert!(format!("{error:#}").contains("decision"), "{error:#}");
        let error = unknown_in_meeting
            .err()
            .context("an unknown key of the meeting rule loaded")?;
        assert!(format!("{error:#}").contains("held"), "{error:#}");
        Ok(())
    }

    /// `open` in `[settle]` lists the item statuses that mean an item is still open; a table that
    /// sets none counts only `open` as open.
    #[test]
    fn settle_lists_the_open_statuses_and_defaults_to_open() -> Result<()> {
        let root = scratch()?;
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[settle]\nopen = [\"open\", \"draft\", \"todo\", \"in_progress\"]\n",
        )?;
        let listed = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[settle]\npeople = [\"Ada Lovelace\"]\n",
        )?;
        let unlisted = TreeConfig::load(&root);
        remove_scratch(&root)?;

        let listed = listed?.settle.context("no [settle] table")?;
        assert_eq!(listed.open, ["open", "draft", "todo", "in_progress"]);
        let unlisted = unlisted?.settle.context("no [settle] table")?;
        assert_eq!(unlisted.open, ["open"]);
        Ok(())
    }

    /// A tree that sets no page size gets [`DEFAULT_PAGE_MESSAGES`], so a large first backfill
    /// is paged without any configuration; a tree may set its own, and a page holds at least one
    /// message, since a page of none would never move on.
    #[test]
    fn the_page_size_defaults_to_500_and_is_at_least_one() -> Result<()> {
        let root = scratch()?;
        std::fs::write(root.join("ctx.toml"), "version = 1\n")?;
        let unset = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[ingest]\nbackfill_hours = 48\n",
        )?;
        let other_ingest_keys = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[ingest]\npage_messages = 0\n",
        )?;
        let zero = TreeConfig::load(&root);
        std::fs::write(
            root.join("ctx.toml"),
            "version = 1\n\n[ingest]\npage_messages = 200\n",
        )?;
        let set = TreeConfig::load(&root);
        remove_scratch(&root)?;

        assert_eq!(DEFAULT_PAGE_MESSAGES, 500);
        assert_eq!(unset?.ingest.page_messages, 500);
        assert_eq!(other_ingest_keys?.ingest.page_messages, 500);
        assert_eq!(TreeConfig::default().ingest.page_messages, 500);
        let error = zero.err().context("a page of no messages loaded")?;
        assert!(format!("{error:#}").contains("page_messages"));
        assert_eq!(set?.ingest.page_messages, 200);
        Ok(())
    }

    #[test]
    fn source_id_must_be_a_safe_state_key() -> Result<()> {
        let root = scratch()?;
        for source_id in ["../x", "/tmp/x", "source/id"] {
            std::fs::write(
                root.join("ctx.toml"),
                format!(
                    "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"{source_id}\"\nkind = \"echo\"\nscheme = \"echo\"\n"
                ),
            )?;

            let result = TreeConfig::load(&root);
            let error = result
                .err()
                .context("unsafe source id unexpectedly loaded")?;
            assert!(format!("{error:#}").contains(source_id));
        }
        remove_scratch(&root)
    }

    #[test]
    fn state_base_honours_xdg_state_home() -> Result<()> {
        let environment = [("XDG_STATE_HOME", "/x/state"), ("HOME", "/home/u")];
        assert_eq!(
            state_base_from(&environment, &UserConfig::default())?,
            PathBuf::from("/x/state/ctx")
        );
        Ok(())
    }

    #[test]
    fn state_dir_uses_the_tree_scoped_layout() {
        let state = StateDir::new(PathBuf::from("/var/state/ctx/example"));
        assert_eq!(
            state.store(),
            PathBuf::from("/var/state/ctx/example/store.sqlite3")
        );
        assert_eq!(
            state.fetch_lock(),
            PathBuf::from("/var/state/ctx/example/fetch.lock")
        );
        assert_eq!(
            state.fetch_index(),
            PathBuf::from("/var/state/ctx/example/fetch-index.sqlite3")
        );
        assert_eq!(
            state.source_state("source"),
            PathBuf::from("/var/state/ctx/example/sources/source")
        );
    }

    #[test]
    fn data_dir_holds_the_files_shared_between_machines() {
        let data = DataDir::new(PathBuf::from("/mnt/share/memory"));
        assert_eq!(data.windows(), PathBuf::from("/mnt/share/memory/windows"));
        assert_eq!(
            data.cursors(),
            PathBuf::from("/mnt/share/memory/cursors.json")
        );
        assert_eq!(
            data.marker(),
            PathBuf::from("/mnt/share/memory/marker.json")
        );
        assert_eq!(
            data.marker_page(),
            PathBuf::from("/mnt/share/memory/marker-page.json")
        );
        assert_eq!(
            data.fetch_index(),
            PathBuf::from("/mnt/share/memory/fetch-index/index.sqlite3")
        );
        assert_eq!(
            data.source_state("slack"),
            PathBuf::from("/mnt/share/memory/sources/slack")
        );
    }

    #[test]
    fn the_environment_data_dir_wins_over_tree_configuration() {
        let mut config = TreeConfig::default();
        assert_eq!(data_dir_from(None, &config), None);

        config.data_dir = Some(PathBuf::from("/mnt/share/memory"));
        assert_eq!(
            data_dir_from(None, &config),
            Some(PathBuf::from("/mnt/share/memory"))
        );
        assert_eq!(
            data_dir_from(Some(PathBuf::from("/mnt/other")), &config),
            Some(PathBuf::from("/mnt/other"))
        );
    }
}
