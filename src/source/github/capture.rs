//! Optional private evidence for the comment comparison. The ordinary fetch logs no payloads.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Serialize;
use serde_json::Value;

use super::{GithubApi, Listing, Page, Repo, RepositoryRead};
use crate::api::github::Throttled;

const FILE_ENV: &str = "CTX_GITHUB_COMMENT_CAPTURE";

#[derive(Clone, Copy)]
pub(super) enum Part {
    Feed,
    Parent,
    Discussion,
    Inline,
}

#[derive(Default, Serialize)]
struct Evidence {
    feed: BTreeMap<String, Value>,
    parents: BTreeMap<String, Value>,
    comments: BTreeMap<String, Value>,
}

pub(crate) struct Capture {
    path: PathBuf,
    evidence: Mutex<Option<Evidence>>,
}

impl Capture {
    pub(crate) fn from_env() -> Result<Option<Self>> {
        let Some(path) = std::env::var_os(FILE_ENV).map(PathBuf::from) else {
            return Ok(None);
        };
        match std::fs::symlink_metadata(&path) {
            Ok(_) => bail!("GitHub comment capture already exists: {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking the GitHub comment capture path"),
        }
        Ok(Some(Self {
            path,
            evidence: Mutex::new(None),
        }))
    }

    pub(crate) fn publish(&self) -> Result<()> {
        let Some(evidence) = self
            .evidence
            .lock()
            .map_err(|_| anyhow!("GitHub capture lock poisoned"))?
            .take()
        else {
            return Ok(());
        };
        crate::atomic::create_private(&self.path, |file| {
            serde_json::to_writer(file, &evidence).context("writing GitHub comment capture")
        })
    }
}

pub(super) fn run<C: GithubApi>(
    api: &C,
    scheme: &str,
    output: Option<&Capture>,
    fetch: impl FnOnce(&Recording<'_, C>) -> Result<()>,
) -> Result<()> {
    let capture = Recording {
        api,
        scheme,
        evidence: output.map(|_| RefCell::new(Evidence::default())),
    };
    fetch(&capture)?;
    if let Some((output, evidence)) = output.zip(capture.evidence) {
        let mut saved = output
            .evidence
            .lock()
            .map_err(|_| anyhow!("GitHub capture lock poisoned"))?;
        if saved.is_some() {
            bail!("GitHub comment capture needs a single GitHub source");
        }
        *saved = Some(evidence.into_inner());
    }
    Ok(())
}

pub(super) struct Recording<'a, C> {
    api: &'a C,
    scheme: &'a str,
    evidence: Option<RefCell<Evidence>>,
}

impl<C: GithubApi> GithubApi for Recording<'_, C> {
    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&Throttled, bool) -> bool,
    ) -> Result<Option<Listing>> {
        self.api.repositories(installation, on_limit)
    }

    fn get(&self, installation: u64, url: &str) -> Result<Page> {
        self.api.get(installation, url)
    }

    fn graphql(&self, installation: u64, request: &Value) -> Result<Value> {
        self.api.graphql(installation, request)
    }

    fn repository(&self, installation: u64, owner: &str, name: &str) -> Result<RepositoryRead> {
        self.api.repository(installation, owner, name)
    }

    fn read_tokens_again(&self) -> Result<()> {
        self.api.read_tokens_again()
    }

    fn readiness_limited(&self, installation: u64) -> bool {
        self.api.readiness_limited(installation)
    }

    fn capture(&self, repo: &Repo, part: Part, parent: Option<u64>, item: &Value) {
        let pointer = |number| format!("{}:{}/{}#{number}", self.scheme, repo.owner, repo.name);
        let Some(evidence) = &self.evidence else {
            return;
        };
        let mut evidence = evidence.borrow_mut();
        match part {
            Part::Feed | Part::Parent => {
                let Some(number) = item.get("number").and_then(Value::as_u64) else {
                    return;
                };
                let map = if matches!(part, Part::Feed) {
                    &mut evidence.feed
                } else {
                    &mut evidence.parents
                };
                keep_newest(map, pointer(number), item);
            }
            Part::Discussion | Part::Inline => {
                let (Some(parent), Some(id)) = (parent, item.get("id").and_then(Value::as_u64))
                else {
                    return;
                };
                let suffix = if matches!(part, Part::Discussion) {
                    "comment"
                } else {
                    "review-comment"
                };
                keep_newest(
                    &mut evidence.comments,
                    format!("{}/{suffix}/{id}", pointer(parent)),
                    item,
                );
            }
        }
    }
}

fn keep_newest(map: &mut BTreeMap<String, Value>, key: String, item: &Value) {
    let timestamp = |value: &Value| super::records::item_time(value, "updated_at");
    if map
        .get(&key)
        .is_none_or(|previous| timestamp(previous) <= timestamp(item))
    {
        map.insert(key, item.clone());
    }
}
