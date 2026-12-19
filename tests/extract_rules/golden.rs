//! The guard on `render::RENDERER_VERSION`, the hand-kept version of what the extractor does
//! with an answer: what the renderer writes, what the checks refuse and the tier each quote
//! takes. The fixture records that version beside what all three give a fixed unit; a change to
//! any of them with no bump fails here and names the version to bump.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::eligibility::AuthorKind;
use ctx_memory::extract::config::Config;
use ctx_memory::extract::render::{self, RENDERER_VERSION};
use ctx_memory::extract::tier::{tier, Facts};
use ctx_memory::extract::{check, verdict};

use super::{answered, question_unit, ANSWER, REPLY, ROOT};

/// The setting that writes the fixture again, after a bump.
const WRITE: &str = "CTX_WRITE_GOLDEN";

/// The settled question's record, as the tree holds it.
const QUESTION: &str = "---\ntype: question\nstatus: open\ntitle: 'When does the widget release launch?'\nquestion: When does the widget release launch?\nrevisit_by: 2026-11-13\nowner: Kim Lee\nquotes:\n  - quote: \"Could someone confirm the launch date for the widget release?\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 1\n---\nAsked in the release channel.\n";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extract-golden.json")
}

/// What the renderer, the checks and the tiers give the golden unit: the question settled with
/// a new commitment minted, an answer the checks refuse, and the tier of one quote of each kind.
fn now() -> Result<Value> {
    let question = question_unit()?;
    let config = Config::from_json(&json!({
        "tiers": {"slack_user_ids": ["U0KIM"], "email_domains": ["example.com"]},
        "meetings": {"transcript_streams": ["meet"]}
    }))?;
    let mut answer = answered();
    if let Some(minted) = answer.get_mut("new_records").and_then(Value::as_array_mut) {
        minted.push(json!({
            "key": "announce-the-launch", "type": "commitment", "title": "Announce the launch",
            "item": "Announce the launch date.", "owner": "Kim Lee", "owner_note": null,
            "date": null, "waiting_on": [], "state": "open",
            "quotes": [{"pointer": REPLY, "quote": ANSWER}]
        }));
    }
    let settled = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let plan = render::plan(&question, &settled, &config, "2026-12-19".parse()?)?;
    let mut rendered = serde_json::Map::new();
    for edit in &plan.edits {
        rendered.insert(edit.path.clone(), json!(render::apply(QUESTION, edit)?));
    }
    for file in &plan.new {
        rendered.insert(file.path.clone(), json!(file.content));
    }
    let refused = json!({
        "records": [{"id": "r1", "evidence": [{"pointer": REPLY, "quote": "not in the reply", "bears": "settles"}], "state": "answered"}],
        "new_records": [],
        "dispositions": []
    });
    let refused = verdict::parse(&refused).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let refusals: Vec<String> = check::check(&question, &refused, &[], &config)
        .iter()
        .map(|reason| format!("{}: {}", reason.summary(), reason.detail))
        .collect();
    let person = |kind, stream, author, author_id| Facts {
        kind: Some(kind),
        stream,
        author,
        author_id,
        author_kind: AuthorKind::Person,
        title: None,
    };
    let quotes = [
        (
            "slack colleague",
            person("slack", "C0EXAMPLE01", Some("Kim Lee"), Some("U0KIM")),
        ),
        (
            "slack other",
            person("slack", "C0EXAMPLE01", Some("Ana Ortiz"), Some("U0ANA")),
        ),
        (
            "mail colleague",
            person("gmail", "gmail", Some("Kim <kim@example.com>"), None),
        ),
        (
            "calendar",
            person("calendar", "primary", Some("kim@example.com"), None),
        ),
        ("transcript", person("drive", "meet", Some("Kim Lee"), None)),
        (
            "agent",
            Facts {
                author_kind: AuthorKind::Agent,
                ..person(
                    "github",
                    "github:example-org/widgets",
                    Some("build-agent"),
                    None,
                )
            },
        ),
    ];
    let tiers: serde_json::Map<String, Value> = quotes
        .iter()
        .map(|(name, facts)| ((*name).to_owned(), json!(tier(facts, &config))))
        .collect();
    Ok(json!({
        "renderer_version": RENDERER_VERSION,
        "thread": ROOT,
        "rendered": rendered,
        "refusals": refusals,
        "tiers": tiers,
    }))
}

/// What the renderer, the checks and the tiers give the golden unit is what the fixture records
/// beside `RENDERER_VERSION`. A change to any of them fails here, naming the version to bump;
/// with the bump, `CTX_WRITE_GOLDEN=1` writes the fixture again, and refuses to without one.
/// Control: a renderer that writes one byte more, with no bump, fails.
#[test]
fn the_golden_unit_changes_only_with_the_renderer_version() -> Result<()> {
    let now = now()?;
    let path = fixture();
    let recorded: Option<Value> = std::fs::read_to_string(&path)
        .ok()
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .context("reading the golden fixture")?;
    let version_of = |value: &Value| value.get("renderer_version").and_then(Value::as_u64);
    if std::env::var_os(WRITE).is_some_and(|value| value == "1") {
        if let Some(recorded) = &recorded {
            if version_of(recorded) == Some(u64::from(RENDERER_VERSION)) && *recorded != now {
                bail!(
                    "the golden unit's output changed and render::RENDERER_VERSION is still \
                     {RENDERER_VERSION}: bump it to {} before writing the fixture",
                    RENDERER_VERSION + 1
                );
            }
        }
        std::fs::write(&path, format!("{}\n", serde_json::to_string_pretty(&now)?))?;
        return Ok(());
    }
    let recorded = recorded.context("tests/fixtures/extract-golden.json is missing")?;
    if recorded == now {
        return Ok(());
    }
    if version_of(&recorded) == Some(u64::from(RENDERER_VERSION)) {
        bail!(
            "what the renderer, the checks or the tiers give the golden unit changed, and \
             render::RENDERER_VERSION is still {RENDERER_VERSION}: bump it to {}, then write the \
             fixture again with {WRITE}=1.\nrecorded: {recorded:#}\nnow: {now:#}",
            RENDERER_VERSION + 1
        );
    }
    bail!(
        "render::RENDERER_VERSION is {RENDERER_VERSION}, and the fixture records {:?}: write it \
         again with {WRITE}=1",
        version_of(&recorded)
    )
}
