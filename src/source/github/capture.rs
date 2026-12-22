//! Optional private evidence for the comment comparison. The ordinary fetch logs no payloads.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::time::Instant;

use anyhow::{Context as _, Result};
use serde::Serialize;
use serde_json::Value;

use super::{GithubApi, Listing, Page, Repo, RepositoryRead};
use crate::api::client::RetryRun;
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

pub(super) fn run<C: GithubApi>(
    api: &C,
    scheme: &str,
    fetch: impl FnOnce(&Recording<'_, C>) -> Result<()>,
) -> Result<()> {
    let file = std::env::var_os(FILE_ENV).map(open_file).transpose()?;
    let capture = Recording {
        api,
        scheme,
        evidence: file.as_ref().map(|_| RefCell::new(Evidence::default())),
    };
    fetch(&capture)?;
    if let Some((file, evidence)) = file.zip(capture.evidence) {
        serde_json::to_writer(file, &evidence.into_inner())
            .context("writing GitHub comment capture")?;
    }
    Ok(())
}

fn open_file(path: std::ffi::OsString) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .context("creating a new private GitHub comment capture")
}

pub(super) struct Recording<'a, C> {
    api: &'a C,
    scheme: &'a str,
    evidence: Option<RefCell<Evidence>>,
}

impl<C: GithubApi> GithubApi for Recording<'_, C> {
    fn transient_retries(&self) -> &RetryRun {
        self.api.transient_retries()
    }

    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&Throttled, bool) -> bool,
    ) -> Result<Option<Listing>> {
        self.api.repositories(installation, on_limit)
    }

    fn get(&self, installation: u64, url: &str, deadline: Instant) -> Result<Page> {
        self.api.get(installation, url, deadline)
    }

    fn graphql(&self, installation: u64, request: &Value, deadline: Instant) -> Result<Value> {
        self.api.graphql(installation, request, deadline)
    }

    fn repository(
        &self,
        installation: u64,
        owner: &str,
        name: &str,
        deadline: Instant,
    ) -> Result<RepositoryRead> {
        self.api.repository(installation, owner, name, deadline)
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
