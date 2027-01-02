use anyhow::Result;
use serde_json::Value;

use crate::api::github::{GithubClient, Listing, Page, Repo, RepositoryRead};

use super::capture;

/// What the source needs from GitHub, so a test can supply its own.
pub(super) trait GithubApi {
    fn transient_retries(&self) -> &crate::api::client::RetryRun;
    /// Gets a read-only token for `installation`, minted or read from the token secret, and
    /// lists the repositories it covers, or `None` when GitHub refused that to protect a rate
    /// limit.
    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&crate::api::github::Throttled, bool) -> bool,
    ) -> Result<Option<Listing>>;
    /// `GET url` with `installation`'s token. With a token secret, a `401` is an error carrying
    /// [`crate::api::github::Unauthorized`].
    fn get(&self, installation: u64, url: &str, deadline: std::time::Instant) -> Result<Page>;
    /// Posts one GraphQL request with `installation`'s token and returns GitHub's answer.
    fn graphql(
        &self,
        installation: u64,
        request: &Value,
        deadline: std::time::Instant,
    ) -> Result<Value>;
    /// Reads the repository `owner/name` with `installation`'s token, as a repository
    /// `public_repositories` names is read.
    fn repository(
        &self,
        installation: u64,
        owner: &str,
        name: &str,
        deadline: std::time::Instant,
    ) -> Result<RepositoryRead>;
    /// Reads the token secret again, after GitHub refused one of its tokens; with an app key,
    /// does nothing.
    fn read_tokens_again(&self) -> Result<()>;
    fn readiness_limited(&self, _installation: u64) -> bool {
        false
    }
    fn capture(&self, _repo: &Repo, _part: capture::Part, _parent: Option<u64>, _item: &Value) {}
}

impl GithubApi for GithubClient {
    fn transient_retries(&self) -> &crate::api::client::RetryRun {
        &self.transient_retries
    }

    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&crate::api::github::Throttled, bool) -> bool,
    ) -> Result<Option<Listing>> {
        Self::repositories(self, installation, on_limit)
    }

    fn get(&self, installation: u64, url: &str, deadline: std::time::Instant) -> Result<Page> {
        self.get_page_until(installation, url, deadline)
    }

    fn graphql(
        &self,
        installation: u64,
        request: &Value,
        deadline: std::time::Instant,
    ) -> Result<Value> {
        self.graphql_until(installation, request, deadline)
    }

    fn repository(
        &self,
        installation: u64,
        owner: &str,
        name: &str,
        deadline: std::time::Instant,
    ) -> Result<RepositoryRead> {
        self.repository_until(installation, owner, name, deadline)
    }

    fn read_tokens_again(&self) -> Result<()> {
        Self::read_tokens_again(self)
    }

    fn readiness_limited(&self, installation: u64) -> bool {
        Self::readiness_limited(self, installation)
    }
}
