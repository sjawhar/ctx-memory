//! `ctx extract filter --check`: checks `extract.toml`'s filter rules against samples, with no
//! server.

use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::Value;

use crate::extract_toml::Config;
use crate::output::{Outcome, Sink};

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
