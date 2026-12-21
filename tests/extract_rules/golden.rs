//! The guard on `render::RENDERER_VERSION`, the hand-kept version of what the extractor does
//! with an answer. The fixture records it beside selected renderer, check and tier outputs; a
//! change to those outputs with no bump fails here. Other paths still need review.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::eligibility::AuthorKind;
use ctx_memory::extract::render::{self, RENDERER_VERSION};
use ctx_memory::extract::tier::{tier, Facts};
use ctx_memory::extract::{check, verdict};
use ctx_memory::extract_toml::Config;

use super::{answered, message, question_unit, record, unit, ANSWER, REPLY, ROOT};

/// The setting that writes the fixture again, after a bump.
const WRITE: &str = "CTX_WRITE_GOLDEN";

/// The settled question's record, as the tree holds it.
const QUESTION: &str = "---\ntype: question\nstatus: open\ntitle: 'When does the widget release launch?'\nquestion: When does the widget release launch?\nrevisit_by: 2026-11-13\nowner: Kim Lee\nquotes:\n  - quote: \"Could someone confirm the launch date for the widget release?\"\n    source: \"slack:C0EXAMPLE01/1793000000.000100\"\n    tier: 1\n---\nAsked in the release channel.\n";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/extract-golden.json")
}

/// A passed meeting with no notes stored takes its row outcomes and becomes `unconfirmed`.
/// A held meeting with stored notes stays held against a quoted cancellation.
fn meeting_rows(config: &Config) -> Result<Vec<(String, String)>> {
    let notes = "drive:1notes000000000000000000000";
    let raw = "---\ntype: meeting\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees:\n  - kim@example.com\nstatus: scheduled\n---\n# Weekly sync\n\n## Decisions\n\n1. Ship the beta on Monday\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Kim | Draft the plan |\n";
    let mut view = record(
        "meetings/2026-10-30-weekly-sync.md",
        "meeting",
        "scheduled",
        (notes, "The beta ships on Monday."),
    );
    if let Some(object) = view.as_object_mut() {
        object.insert("date".to_owned(), json!("2026-10-30"));
        object.insert("notes_stored".to_owned(), json!(false));
        object.insert(
            "rows".to_owned(),
            json!([
                {"id": "d1", "text": "Ship the beta on Monday", "open": true},
                {"id": "a1", "text": "Kim | Draft the plan", "open": true}
            ]),
        );
    }
    let mut meeting = unit(&json!({
        "thread_key": notes,
        "messages": [{
            "pointer": notes, "window": "20261030T120000Z-0000", "ts": "2026-10-30T18:40:00Z",
            "stream": "drive", "kind": "drive", "author": "Kim Lee", "author_kind": "person",
            "title": "Planning notes",
            "text": "Kim drafted the plan.\nThe beta ships on Monday.", "new": true,
            "cited": false
        }],
        "records": [view]
    }))?;
    let answer = json!({
        "records": [{"id": "r1", "evidence": [], "rows": [
            {"row": "a1", "outcome": "Plan drafted", "pointer": notes, "quote": "Kim drafted the plan."},
            {"row": "d1", "outcome": "The beta ships on Monday", "pointer": notes, "quote": "The beta ships on Monday."}
        ]}],
        "new_records": [],
        "dispositions": []
    });
    let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let plan = render::plan(&meeting, &verdict, config, "2026-12-19".parse()?)?;
    let mut written: Vec<(String, String)> = plan
        .edits
        .iter()
        .map(|edit| Ok((edit.path.clone(), render::apply(raw, edit)?)))
        .collect::<Result<_>>()?;
    let held = meeting
        .records
        .first_mut()
        .context("golden meeting record")?;
    "meetings/2026-10-30-held-sync.md".clone_into(&mut held.path);
    held.status = Some("held".to_owned());
    held.notes_stored = Some(true);
    let held_raw = raw.replace("status: scheduled", "status: held");
    let cancellation = json!({
        "records": [{"id": "r1", "evidence": [], "state": "cancelled",
                     "state_pointer": notes, "state_quote": "The beta ships on Monday."}],
        "new_records": [],
        "dispositions": []
    });
    let verdict =
        verdict::parse(&cancellation).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let held_plan = render::plan(&meeting, &verdict, config, "2026-12-19".parse()?)?;
    let held_text = match held_plan.edits.as_slice() {
        [] => held_raw,
        [edit] => render::apply(&held_raw, edit)?,
        edits => bail!("expected at most one meeting edit, got {}", edits.len()),
    };
    written.push(("meetings/2026-10-30-held-sync.md".to_owned(), held_text));
    Ok(written)
}

/// A daily spend that supersedes the older current values of its series, and a new decision
/// that names who decided.
fn series_and_decision(config: &Config) -> Result<Vec<(String, String)>> {
    let spend = "slack:C0EXAMPLE06/1794600000.000100";
    let text = "Daily spend: 120 USD for November 13. Kim Lee decided to cap it at 150 USD.";
    let thread = unit(&json!({
        "thread_key": spend,
        "messages": [message(spend, "2026-11-13T09:00:00Z", "Bo Berg", "U0BO", text)],
        "series": [{"name": "daily spend", "as_of": "2026-11-12", "value": 115, "unit": "USD",
            "current": [{"path": "metrics/daily-spend-2026-11-12.md", "sha256": "2".repeat(64), "as_of": "2026-11-12"}]}]
    }))?;
    let answer = json!({
        "records": [],
        "new_records": [
            {"key": "daily-spend-2026-11-13", "type": "metric", "title": "Daily spend 2026-11-13",
             "item": "Daily spend: 120 USD.", "owner": null, "owner_note": null, "date": null,
             "waiting_on": [], "state": "current", "name": "daily spend", "value": 120,
             "unit": "USD", "as_of": "2026-11-13",
             "quotes": [{"pointer": spend, "quote": "Daily spend: 120 USD for November 13."}]},
            {"key": "cap-daily-spend", "type": "decision", "title": "Daily spend is capped",
             "item": "Cap the daily spend at 150 USD.", "owner": null, "owner_note": null,
             "date": null, "waiting_on": [], "decided_by": "Kim Lee", "state": "decided",
             "quotes": [{"pointer": spend, "quote": "Kim Lee decided to cap it at 150 USD."}]}
        ],
        "dispositions": []
    });
    let verdict = verdict::parse(&answer).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    let plan = render::plan(&thread, &verdict, config, "2026-12-19".parse()?)?;
    let older = "---\ntype: metric\nstatus: current\ntitle: Daily spend 2026-11-12\nname: daily spend\nvalue: 115\nunit: USD\nas_of: 2026-11-12\n---\nDaily spend: 115 USD.\n";
    let mut written = Vec::new();
    for edit in &plan.edits {
        written.push((edit.path.clone(), render::apply(older, edit)?));
    }
    for file in &plan.new {
        written.push((file.path.clone(), file.content.clone()));
    }
    Ok(written)
}

fn quote_tiers(config: &Config) -> serde_json::Map<String, Value> {
    let person = |kind, stream, author, author_id| Facts {
        kind: Some(kind),
        stream,
        author,
        author_id,
        gmail_relay: None,
        author_kind: AuthorKind::Person,
        title: None,
    };
    let outside = ctx_memory::source::gmail::Relay {
        original: Some("outside@partner.example".to_owned()),
    };
    let colleague = ctx_memory::source::gmail::Relay {
        original: Some("person@example.com".to_owned()),
    };
    let unknown = ctx_memory::source::gmail::Relay { original: None };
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
            "mail relay outside",
            Facts {
                gmail_relay: Some(&outside),
                ..person("gmail", "me", Some("List <list@example.com>"), None)
            },
        ),
        (
            "mail relay colleague",
            Facts {
                gmail_relay: Some(&colleague),
                ..person("gmail", "me", Some("List <list@example.com>"), None)
            },
        ),
        (
            "mail relay unknown",
            Facts {
                gmail_relay: Some(&unknown),
                ..person("gmail", "me", Some("List <list@example.com>"), None)
            },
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
    quotes
        .iter()
        .map(|(name, facts)| ((*name).to_owned(), json!(tier(facts, config))))
        .collect()
}

/// What the renderer, the checks and the tiers give the golden unit: the question settled with
/// a new commitment minted, a passed meeting's row outcomes, a metric series superseded and a
/// decision that names who decided, an answer the checks refuse, and the tier of one quote of
/// each kind.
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
    for (path, text) in meeting_rows(&config)?
        .into_iter()
        .chain(series_and_decision(&config)?)
    {
        rendered.insert(path, json!(text));
    }
    let refused = json!({
        "records": [{"id": "r1", "evidence": [{"pointer": REPLY, "quote": "not in the reply", "bears": "settles"}], "state": "answered"}],
        "new_records": [],
        "dispositions": []
    });
    let refused = verdict::parse(&refused).map_err(|reasons| anyhow::anyhow!("{reasons:?}"))?;
    // What the checks give: each reason's rule, what it is about and the words sent back to
    // the model. The log form of a reason (`Reason::summary`) reaches no model and no record.
    let refusals: Vec<String> = check::check(&question, &refused, &[], &config)
        .iter()
        .map(|reason| format!("{} {}: {}", reason.kind, reason.about, reason.detail))
        .collect();
    let tiers = quote_tiers(&config);
    Ok(json!({
        "renderer_version": RENDERER_VERSION,
        "thread": ROOT,
        "rendered": rendered,
        "refusals": refusals,
        "tiers": tiers,
    }))
}

/// Selected renderer, check and tier outputs match the fixture's `RENDERER_VERSION`. A change
/// to those outputs fails here, naming the version to bump; with the bump, `CTX_WRITE_GOLDEN=1`
/// writes the fixture again, and refuses to without one. Control: a renderer that writes one
/// byte more, with no bump, fails.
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
