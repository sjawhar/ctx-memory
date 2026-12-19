//! The settings `extract.toml` holds, as the thread ingest reads them: who counts as a colleague
//! for a quote's tier, which streams are meeting transcripts and the zone a meeting with no
//! event time reads their days in, and the filter rules that drop a build farm's requests and
//! other automated traffic before the model sees it.

use std::fmt;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono_tz::Tz;
use regex::Regex;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;

use crate::output::{Outcome, Sink};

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
    /// Email domains whose addresses are colleagues', for Gmail authors.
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
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meetings {
    /// The streams whose every message is a meeting transcript.
    #[serde(default)]
    pub transcript_streams: Vec<String>,
    /// The IANA zone a meeting record with no event time reads its transcripts' days in; `UTC`
    /// when the file names none. A name that is no IANA zone is refused, as an unknown key is.
    #[serde(default = "utc", deserialize_with = "iana_zone")]
    pub zone: Tz,
}

impl Default for Meetings {
    fn default() -> Self {
        Self {
            transcript_streams: Vec::new(),
            zone: utc(),
        }
    }
}

fn utc() -> Tz {
    Tz::UTC
}

/// An IANA zone name, such as `America/Los_Angeles`.
fn iana_zone<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Tz, D::Error> {
    let name = String::deserialize(deserializer)?;
    name.parse::<Tz>()
        .map_err(|_| de::Error::custom(format!("{name} is no IANA time zone name")))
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
                _ => bail!(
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

/// `ctx extract filter --check`: every must-drop sample is dropped, every must-keep one kept,
/// and every rule drops a must-drop sample no other rule drops, so removing any rule fails the
/// check.
///
/// # Errors
///
/// Returns an error when the file or the samples cannot be read, or are not their shape.
pub fn filter_check(check: &Path, samples: &Path, sink: &mut Sink<'_>) -> Result<Outcome> {
    let text =
        std::fs::read_to_string(check).with_context(|| format!("reading {}", check.display()))?;
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", check.display()))?;
    let config = Config::from_json(&serde_json::to_value(table)?)?;
    let filter = config.filter()?;
    let lines = std::fs::read_to_string(samples)
        .with_context(|| format!("reading {}", samples.display()))?;
    let mut must_drop = Vec::new();
    let mut must_keep = Vec::new();
    for (number, line) in lines
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        let sample: Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {} is not JSON", samples.display(), number + 1))?;
        let field = |name: &str| {
            sample
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("{} line {} has no {name}", samples.display(), number + 1))
        };
        let label = sample.get("pointer").and_then(Value::as_str).map_or_else(
            || format!("line {}", number + 1),
            |pointer| format!("line {} ({pointer})", number + 1),
        );
        let entry = (label, field("stream")?, field("text")?);
        match field("expect")?.as_str() {
            "drop" => must_drop.push(entry),
            "keep" => must_keep.push(entry),
            other => bail!(
                "{} line {}: expect is {other}, not drop or keep",
                samples.display(),
                number + 1
            ),
        }
    }
    let mut wrong = 0;
    let mut dropped = Vec::with_capacity(must_drop.len());
    for (label, stream, text) in &must_drop {
        let drops = filter.drops(stream, text).is_some();
        if !drops {
            writeln!(
                sink.out,
                "ctx extract filter: must-drop sample {label} is kept"
            )?;
            wrong += 1;
        }
        dropped.push(drops);
    }
    for (label, stream, text) in &must_keep {
        if let Some(rule) = filter.drops(stream, text) {
            writeln!(
                sink.out,
                "ctx extract filter: must-keep sample {label} is dropped by {rule}"
            )?;
            wrong += 1;
        }
    }
    for name in filter.names() {
        let without = filter.without(name);
        let needed = must_drop
            .iter()
            .zip(&dropped)
            .any(|((_, stream, text), drops)| *drops && without.drops(stream, text).is_none());
        if !needed {
            writeln!(
                sink.out,
                "ctx extract filter: rule {name} drops no must-drop sample that no other rule drops; removing it would fail nothing"
            )?;
            wrong += 1;
        }
    }
    writeln!(
        sink.out,
        "ctx extract filter: {} must-drop, {} must-keep, {wrong} wrong",
        must_drop.len(),
        must_keep.len()
    )?;
    Ok(if wrong == 0 {
        Outcome::Pass
    } else {
        Outcome::Code(1)
    })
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
