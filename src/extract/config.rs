//! The settings `extract.toml` holds, as the thread ingest reads them: who counts as a colleague
//! for a quote's tier, which streams are meeting transcripts, and the filter rules that drop a
//! build farm's requests and other automated traffic before the model sees it.

use std::fmt;

use anyhow::{Context as _, Result};
use regex::Regex;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::Deserialize;

/// The whole file. A key it does not know is refused, so a misspelt list is an error rather
/// than a list that silently holds nobody.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub tiers: Tiers,
    #[serde(default)]
    pub meetings: Meetings,
    #[serde(default, rename = "filter")]
    pub filters: Vec<FilterRule>,
}

/// The facts by which an author is a colleague, whose own message is a tier-2 quote.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tiers {
    /// Email domains whose addresses are colleagues', for Gmail and Calendar authors.
    #[serde(default)]
    pub email_domains: Vec<String>,
    /// GitHub users' numeric ids, compared with a GitHub record's stored `author_id`.
    #[serde(default, deserialize_with = "texts")]
    pub github_user_ids: Vec<String>,
    /// GitHub logins, compared with the stored `author` of a GitHub record that keeps no
    /// `author_id`, as issue-event records do.
    #[serde(default)]
    pub github_logins: Vec<String>,
    /// Slack user ids, compared with a Slack record's stored `author_id`.
    #[serde(default)]
    pub slack_user_ids: Vec<String>,
}

/// `[meetings]`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meetings {
    /// The streams whose every message is a meeting transcript.
    #[serde(default)]
    pub transcript_streams: Vec<String>,
}

/// One `[[filter]]` rule: messages of one GitHub repository or one Slack channel whose text
/// matches `pattern` are dropped before the model sees them.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterRule {
    pub name: String,
    /// `owner/repo`, which a GitHub message's stream names as `github:owner/repo`.
    #[serde(default)]
    pub repository: Option<String>,
    /// A Slack channel id, which a Slack message's stream is.
    #[serde(default)]
    pub channel: Option<String>,
    /// A regular expression matched against the message's text.
    pub pattern: String,
}

impl Config {
    /// The settings in the JSON the rules answer gives as `data.extract`: `null` is a tree with
    /// no `extract.toml`, whose settings are all empty.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is not the file's shape, or a filter rule is not one.
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let config = Self::deserialize(value).context("reading extract.toml's settings")?;
        config.filter()?;
        Ok(config)
    }

    /// The filter rules, each with its pattern built.
    ///
    /// # Errors
    ///
    /// Returns an error when a rule names neither or both of a repository and a channel, or its
    /// pattern is not a regular expression.
    pub fn filter(&self) -> Result<Filter<'_>> {
        let mut rules = Vec::with_capacity(self.filters.len());
        for rule in &self.filters {
            let stream = match (&rule.repository, &rule.channel) {
                (Some(repository), None) => format!("github:{repository}"),
                (None, Some(channel)) => channel.clone(),
                _ => anyhow::bail!(
                    "extract.toml: filter rule {} names one repository or one channel",
                    rule.name
                ),
            };
            let pattern = Regex::new(&rule.pattern)
                .with_context(|| format!("extract.toml: filter rule {}'s pattern", rule.name))?;
            rules.push((rule.name.as_str(), stream, pattern));
        }
        Ok(Filter { rules })
    }
}

/// The filter rules, built: each rule's name, the stream it reads and its pattern.
pub struct Filter<'c> {
    rules: Vec<(&'c str, String, Regex)>,
}

impl<'c> Filter<'c> {
    /// The name of the first rule that drops a message of `stream` with `text`, if any.
    #[must_use]
    pub fn drops(&self, stream: &str, text: &str) -> Option<&'c str> {
        self.rules
            .iter()
            .find(|(_, of, pattern)| of == stream && pattern.is_match(text))
            .map(|(name, _, _)| *name)
    }

    /// Every rule's name, in the file's order.
    pub fn names(&self) -> impl Iterator<Item = &'c str> + '_ {
        self.rules.iter().map(|(name, _, _)| *name)
    }

    /// The rules without the one named `name`.
    #[must_use]
    pub fn without(&self, name: &str) -> Self {
        Self {
            rules: self
                .rules
                .iter()
                .filter(|(rule, _, _)| *rule != name)
                .cloned()
                .collect(),
        }
    }
}

/// A list of strings, each of which may be written as a number: a GitHub user id is a number,
/// and the stored `author_id` it is compared with is its text.
fn texts<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct Texts;
    impl<'de> Visitor<'de> for Texts {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a list of strings or integers")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Vec<String>, A::Error> {
            let mut texts = Vec::new();
            while let Some(item) = items.next_element::<serde_json::Value>()? {
                match item {
                    serde_json::Value::String(text) => texts.push(text),
                    serde_json::Value::Number(number) if number.is_u64() => {
                        texts.push(number.to_string());
                    }
                    other => {
                        return Err(de::Error::custom(format!(
                            "{other} is neither a string nor a whole number"
                        )))
                    }
                }
            }
            Ok(texts)
        }
    }
    deserializer.deserialize_seq(Texts)
}
