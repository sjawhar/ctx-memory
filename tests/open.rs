use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use chrono::{Days, NaiveDate, Utc};
use ctx_memory::{
    config::TreeConfig,
    open::{open_items_with_filters, OpenFilter},
    tree::Tree,
};
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

fn test_root(label: &str) -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-open-{label}-{}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_test_root(root: &Path) -> Result<()> {
    std::fs::remove_dir_all(root).with_context(|| format!("removing {}", root.display()))
}

fn write(root: &Path, relative: &str, content: &str) -> Result<()> {
    let path = root.join(relative);
    let parent = path
        .parent()
        .with_context(|| format!("finding parent for {}", path.display()))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
}

fn binary() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
}

fn ctx(tree: &Path, arguments: &[&str]) -> Result<Value> {
    let tree = tree.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "--json", "open"])
        .args(arguments)
        .output()
        .context("running ctx")?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn fixture_tree() -> Result<PathBuf> {
    let root = test_root("filters")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "people/bob.md",
        "---\nname: Bob Example\nrole: reviewer\n---\n# Profile\n",
    )?;
    write(
        &root,
        "decisions/review.md",
        "---\ntype: decision\nstatus: open\nowner: \"[[people/bob]]\"\n---\n[[people/bob]] is responsible for the review.\n",
    )?;
    Ok(root)
}

fn item_count(response: &Value) -> Option<usize> {
    response
        .get("data")
        .and_then(|data| data.get("items"))
        .and_then(Value::as_array)
        .map(Vec::len)
}

/// The paths of the open items a response lists, in its order.
fn paths(response: &Value) -> Result<Vec<String>> {
    Ok(response
        .get("data")
        .and_then(|data| data.get("items"))
        .and_then(Value::as_array)
        .context("open items are missing")?
        .iter()
        .filter_map(|item| item.get("path").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

/// A tree of open questions, some waiting on named people and some on nobody.
fn waiting_tree() -> Result<PathBuf> {
    let root = test_root("waiting")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "people/ada.md",
        "---\nname: Ada Lovelace\n---\n# Profile\n",
    )?;
    write(
        &root,
        "questions/budget.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-01\nowner: Grace Hopper\n\
         waiting_on: [Ada Lovelace, Grace Hopper]\n\
         tracked_by: [\"https://example.com/ask/1\"]\n---\nWho approves the budget?\n",
    )?;
    write(
        &root,
        "questions/venue.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-02\nowner: Grace Hopper\n\
         waiting_on: [Grace Hopper]\n---\nWhich venue?\n",
    )?;
    write(
        &root,
        "questions/linked.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-03\nowner: unassigned\n\
         waiting_on: [\"[[people/ada]]\"]\n---\nWho signs?\n",
    )?;
    write(
        &root,
        "questions/nobody.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-04\nowner: Grace Hopper\n---\n\
         Nobody was asked.\n",
    )?;
    write(
        &root,
        "questions/answered.md",
        "---\ntype: question\nstatus: answered\nwaiting_on: [Ada Lovelace]\n---\nSettled.\n",
    )?;
    Ok(root)
}

/// `--waiting-on` keeps the open items that list one of the names, compared as `--owner`
/// compares an owner: the whole name, in any case, also as the `name` of a person record an
/// entry links. A record that waits on nobody, a closed one, a part of a name and a person no
/// record lists match nothing.
#[test]
fn waiting_on_filter_matches_a_listed_person_by_whole_name() -> Result<()> {
    let root = waiting_tree()?;
    let ada = ctx(&root, &["--waiting-on", "ada lovelace"]);
    let grace = ctx(&root, &["--waiting-on", "GRACE HOPPER"]);
    let either = ctx(&root, &["--waiting-on", "Ada Lovelace,Grace Hopper"]);
    let part = ctx(&root, &["--waiting-on", "Lovelace"]);
    let unknown = ctx(&root, &["--waiting-on", "Alan Turing"]);
    remove_test_root(&root)?;

    assert_eq!(
        paths(&ada?)?,
        ["questions/budget.md", "questions/linked.md"]
    );
    assert_eq!(
        paths(&grace?)?,
        ["questions/budget.md", "questions/venue.md"]
    );
    assert_eq!(
        paths(&either?)?,
        [
            "questions/budget.md",
            "questions/venue.md",
            "questions/linked.md"
        ]
    );
    assert_eq!(paths(&part?)?, Vec::<String>::new());
    assert_eq!(paths(&unknown?)?, Vec::<String>::new());
    Ok(())
}

/// A `waiting_on` entry that links a person record matches that record's stem or link target,
/// as an owner link does.
#[test]
fn waiting_on_filter_follows_person_links() -> Result<()> {
    let root = waiting_tree()?;
    let stem = ctx(&root, &["--waiting-on", "ada"]);
    let target = ctx(&root, &["--waiting-on", "people/ada"]);
    remove_test_root(&root)?;

    assert_eq!(paths(&stem?)?, ["questions/linked.md"]);
    assert_eq!(paths(&target?)?, ["questions/linked.md"]);
    Ok(())
}

/// `--waiting-on` and `--owner` together keep only the items that pass both.
#[test]
fn waiting_on_and_owner_filters_must_both_match() -> Result<()> {
    let root = waiting_tree()?;
    let both = ctx(
        &root,
        &["--owner", "grace hopper", "--waiting-on", "ada lovelace"],
    );
    let owner_only = ctx(&root, &["--owner", "grace hopper"]);
    let disjoint = ctx(
        &root,
        &["--owner", "unassigned", "--waiting-on", "grace hopper"],
    );
    remove_test_root(&root)?;

    assert_eq!(paths(&both?)?, ["questions/budget.md"]);
    assert_eq!(
        paths(&owner_only?)?,
        [
            "questions/budget.md",
            "questions/venue.md",
            "questions/nobody.md"
        ]
    );
    assert_eq!(paths(&disjoint?)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn waiting_on_linked_requires_a_linked_filter() -> Result<()> {
    let root = fixture_tree()?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "--json", "open", "--waiting-on", "linked"])
        .output()
        .context("running ctx")?;
    remove_test_root(&root)?;

    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let message = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        message.contains("--waiting-on linked requires --linked"),
        "{value}"
    );
    Ok(())
}

/// Every JSON item carries `waiting_on` and `tracked_by`, as `[]` when the record has none, so
/// a reader can select on them without testing for the key.
#[test]
fn open_json_always_carries_waiting_on_and_tracked_by() -> Result<()> {
    let root = waiting_tree()?;
    let response = ctx(&root, &[]);
    remove_test_root(&root)?;
    let response = response?;
    let items = response
        .pointer("/data/items")
        .and_then(Value::as_array)
        .context("open items are missing")?;
    let item = |path: &str| -> Result<&Value> {
        items
            .iter()
            .find(|item| item.get("path").and_then(Value::as_str) == Some(path))
            .with_context(|| format!("{path} is not listed: {response}"))
    };

    let budget = item("questions/budget.md")?;
    assert_eq!(
        budget.get("waiting_on"),
        Some(&serde_json::json!(["Ada Lovelace", "Grace Hopper"]))
    );
    assert_eq!(
        budget.get("tracked_by"),
        Some(&serde_json::json!(["https://example.com/ask/1"]))
    );
    let nobody = item("questions/nobody.md")?;
    assert_eq!(nobody.get("waiting_on"), Some(&serde_json::json!([])));
    assert_eq!(nobody.get("tracked_by"), Some(&serde_json::json!([])));
    Ok(())
}

/// Every JSON item carries `sha256`, the SHA-256 of its record's bytes, which a guarded
/// `ctx record put` names so the server can tell the record has not changed since.
#[test]
fn open_json_items_carry_each_records_sha256() -> Result<()> {
    use sha2::Digest as _;
    let root = waiting_tree()?;
    let outcome = (|| -> Result<_> {
        let response = ctx(&root, &[])?;
        let listed: Vec<(String, String)> = response
            .pointer("/data/items")
            .and_then(Value::as_array)
            .context("open items are missing")?
            .iter()
            .map(|item| {
                let field = |name: &str| item.get(name).and_then(Value::as_str).map(str::to_owned);
                (
                    field("path").unwrap_or_default(),
                    field("sha256").unwrap_or_default(),
                )
            })
            .collect();
        let expected = paths(&response)?
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(root.join(&path))?;
                Ok((path, format!("{:x}", sha2::Sha256::digest(bytes))))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((listed, expected))
    })();
    remove_test_root(&root)?;
    let (listed, expected) = outcome?;

    assert!(
        expected.len() >= 2,
        "the tree lists too few open items: {expected:?}"
    );
    assert_eq!(listed, expected);
    Ok(())
}

/// The text listing names who an item waits on and what tracks it, and says nothing of either
/// for an item that has neither.
#[test]
fn open_text_names_who_an_item_waits_on_and_what_tracks_it() -> Result<()> {
    let root = waiting_tree()?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "open", "--owner", "grace hopper"])
        .output()
        .context("running ctx open");
    remove_test_root(&root)?;
    let output = output?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");

    assert!(
        stdout.contains("waiting on Ada Lovelace, Grace Hopper"),
        "{stdout}"
    );
    assert!(
        stdout.contains("tracked by https://example.com/ask/1"),
        "{stdout}"
    );
    assert_eq!(stdout.matches("waiting on").count(), 2, "{stdout}");
    assert_eq!(stdout.matches("tracked by").count(), 1, "{stdout}");
    Ok(())
}

/// `--overdue` keeps the items whose deadline has passed and drops those due later and those
/// with no date.
#[test]
fn overdue_lists_only_items_past_their_deadline() -> Result<()> {
    let root = test_root("overdue")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "questions/late.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2000-01-01\nwaiting_on: [Ada Lovelace]\n---\nLate.\n",
    )?;
    write(
        &root,
        "commitments/late.md",
        "---\ntype: commitment\nstatus: open\ndue: 2001-01-01\n---\nAlso late.\n",
    )?;
    write(
        &root,
        "questions/later.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-01\nwaiting_on: [Ada Lovelace]\n---\nLater.\n",
    )?;
    write(
        &root,
        "questions/undated.md",
        "---\ntype: question\nstatus: open\n---\nNo date.\n",
    )?;
    let overdue = ctx(&root, &["--overdue"]);
    let waiting_and_overdue = ctx(&root, &["--overdue", "--waiting-on", "Ada Lovelace"]);
    remove_test_root(&root)?;

    assert_eq!(
        paths(&overdue?)?,
        ["questions/late.md", "commitments/late.md"]
    );
    assert_eq!(paths(&waiting_and_overdue?)?, ["questions/late.md"]);
    Ok(())
}

/// An item is overdue the day after its deadline, not on the day itself.
#[test]
fn an_item_due_today_is_not_overdue() -> Result<()> {
    let today = NaiveDate::from_ymd_opt(2026, 10, 30).context("fixed date is valid")?;
    let yesterday = today
        .checked_sub_days(Days::new(1))
        .context("yesterday is a date")?;
    let root = test_root("overdue-boundary")?;
    write(
        &root,
        "questions/today.md",
        &format!("---\ntype: question\nstatus: open\nrevisit_by: {today}\n---\nToday.\n"),
    )?;
    write(
        &root,
        "questions/yesterday.md",
        &format!("---\ntype: question\nstatus: open\nrevisit_by: {yesterday}\n---\nYesterday.\n"),
    )?;
    let tree = Tree::load(&root, &TreeConfig::default());
    remove_test_root(&root)?;
    let tree = tree?;

    let overdue = open_items_with_filters(
        &tree,
        &OpenFilter {
            overdue: true,
            ..OpenFilter::default()
        },
        today,
    )?;
    let listed: Vec<(&str, Option<i64>)> = overdue
        .iter()
        .map(|item| (item.path.as_str(), item.days_overdue))
        .collect();
    assert_eq!(listed, [("questions/yesterday.md", Some(1))]);

    let all = open_items_with_filters(&tree, &OpenFilter::default(), today)?;
    assert_eq!(all.len(), 2);
    Ok(())
}

#[test]
fn linked_filter_matches_on_any_frontmatter_field() -> Result<()> {
    let root = fixture_tree()?;

    let matching = ctx(
        &root,
        &[
            "--linked",
            "role=other,reviewer",
            "--linked",
            "name=Bob Example",
        ],
    );
    let excluded = ctx(&root, &["--linked", "role=other"]);
    remove_test_root(&root)?;

    assert_eq!(item_count(&matching?), Some(1));
    assert_eq!(item_count(&excluded?), Some(0));
    Ok(())
}

#[test]
fn ambiguous_linked_targets_do_not_match_filters() -> Result<()> {
    let root = fixture_tree()?;
    write(
        &root,
        "people/alternate/bob.md",
        "---\nname: Other Bob\nrole: reviewer\n---\n# Profile\n",
    )?;
    write(
        &root,
        "decisions/ambiguous.md",
        "---\ntype: decision\nstatus: open\n---\n[[bob]] is responsible for the ambiguous review.\n",
    )?;

    let response = ctx(&root, &["--linked", "role=reviewer"]);
    remove_test_root(&root)?;
    let response = response?;
    let paths = response
        .get("data")
        .and_then(|data| data.get("items"))
        .and_then(Value::as_array)
        .context("open items are missing")?
        .iter()
        .filter_map(|item| item.get("path").and_then(Value::as_str))
        .collect::<Vec<_>>();

    assert_eq!(paths, ["decisions/review.md"]);
    Ok(())
}

#[test]
fn owner_linked_requires_a_linked_filter() -> Result<()> {
    let root = fixture_tree()?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "--json", "open", "--owner", "linked"])
        .output()
        .context("running ctx")?;
    remove_test_root(&root)?;

    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout)?;
    assert!(value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .is_some_and(|message| message.contains("--owner linked requires --linked")));
    Ok(())
}

#[test]
fn owner_filter_matches_the_resolved_target_stem_or_name() -> Result<()> {
    let root = fixture_tree()?;

    let stem_match = ctx(&root, &["--owner", "people/bob"]);
    let name_match = ctx(&root, &["--owner", "bob"]);
    let excluded = ctx(&root, &["--owner", "carol"]);
    remove_test_root(&root)?;

    assert_eq!(item_count(&stem_match?), Some(1));
    assert_eq!(item_count(&name_match?), Some(1));
    assert_eq!(item_count(&excluded?), Some(0));
    Ok(())
}

#[test]
fn owner_filter_matches_literal_owner_in_starter_tree() -> Result<()> {
    let starter = Path::new(env!("CARGO_MANIFEST_DIR")).join("starter");
    let response = ctx(&starter, &["--owner", "alice"])?;
    let paths = response
        .get("data")
        .and_then(|data| data.get("items"))
        .and_then(Value::as_array)
        .context("starter open items are missing")?
        .iter()
        .filter_map(|item| item.get("path").and_then(Value::as_str))
        .collect::<Vec<_>>();

    assert_eq!(paths, ["decisions/record-provenance.md"]);
    Ok(())
}

#[test]
fn owner_linked_matches_the_filtered_target() -> Result<()> {
    let root = fixture_tree()?;

    let response = ctx(&root, &["--linked", "role=reviewer", "--owner", "linked"]);
    remove_test_root(&root)?;
    let response = response?;

    assert_eq!(item_count(&response), Some(1));
    assert_eq!(
        response
            .get("data")
            .and_then(|data| data.get("items"))
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("unreviewed")),
        Some(&Value::Null)
    );
    Ok(())
}

/// A tree of open questions whose owners are one person, several people joined by `and` or
/// commas, a near-name of a listed person, or one name that holds the word `and`.
fn shared_owner_tree() -> Result<PathBuf> {
    let root = test_root("shared-owner")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    for (path, revisit_by, owner, waiting_on) in [
        (
            "questions/shared.md",
            "2999-01-01",
            "Ada Lovelace and Alan Turing",
            "[]",
        ),
        (
            "questions/near.md",
            "2999-01-02",
            "Adaline Lovelace and Grace Hopper",
            "[]",
        ),
        ("questions/solo.md", "2999-01-03", "Grace Hopper", "[]"),
        (
            "questions/listed.md",
            "2999-01-04",
            "Katherine Johnson, Grace Hopper, and Alan Turing",
            "[]",
        ),
        (
            "questions/team.md",
            "2999-01-05",
            "Research and Development",
            "[]",
        ),
        (
            "questions/waiting.md",
            "2999-01-06",
            "unassigned",
            "[Dorothy Vaughan AND Mary Jackson]",
        ),
        (
            "questions/andrew.md",
            "2999-01-07",
            "Andrew Wiles and Dorothy Vaughan",
            "[]",
        ),
    ] {
        write(
            &root,
            path,
            &format!(
                "---\ntype: question\nstatus: open\nrevisit_by: {revisit_by}\nowner: {owner}\n\
                 waiting_on: {waiting_on}\n---\nWho answers?\n"
            ),
        )?;
    }
    Ok(root)
}

/// An owner field that joins several people with `and` or commas lists its record for each of
/// them, by whole name in any case, and a one-person owner is matched as before.
#[test]
fn owner_filter_lists_a_shared_record_for_each_owner() -> Result<()> {
    let root = shared_owner_tree()?;
    let ada = ctx(&root, &["--owner", "ada lovelace"]);
    let alan = ctx(&root, &["--owner", "Alan Turing"]);
    let katherine = ctx(&root, &["--owner", "KATHERINE JOHNSON"]);
    let andrew = ctx(&root, &["--owner", "Andrew Wiles"]);
    let grace = ctx(&root, &["--owner", "Grace Hopper"]);
    let mary = ctx(&root, &["--waiting-on", "mary jackson"]);
    remove_test_root(&root)?;

    assert_eq!(paths(&ada?)?, ["questions/shared.md"]);
    assert_eq!(
        paths(&alan?)?,
        ["questions/shared.md", "questions/listed.md"]
    );
    assert_eq!(paths(&katherine?)?, ["questions/listed.md"]);
    assert_eq!(paths(&andrew?)?, ["questions/andrew.md"]);
    assert_eq!(
        paths(&grace?)?,
        [
            "questions/near.md",
            "questions/solo.md",
            "questions/listed.md"
        ]
    );
    assert_eq!(paths(&mary?)?, ["questions/waiting.md"]);
    Ok(())
}

/// A shared owner is split into whole names only: a near-name, a part of a name, words that
/// span a join, or the joining word itself matches no record.
#[test]
fn owner_filter_matches_no_near_name_or_part_of_a_shared_owner() -> Result<()> {
    let root = shared_owner_tree()?;
    let mut responses = Vec::new();
    for name in [
        "Ada",
        "Adaline",
        "Lovelace",
        "Ada Love",
        "Alan",
        "Katherine",
        "Hopper and Alan",
        "rew Wiles",
        "and",
    ] {
        responses.push((name, ctx(&root, &["--owner", name])));
    }
    remove_test_root(&root)?;

    for (name, response) in responses {
        assert_eq!(paths(&response?)?, Vec::<String>::new(), "--owner {name}");
    }
    Ok(())
}

/// The whole owner field still matches, also when the one name it holds has `and` in it.
/// Such a name also reads as the names `and` joins, so `Research` finds it too.
#[test]
fn owner_filter_matches_the_whole_owner_field() -> Result<()> {
    let root = shared_owner_tree()?;
    let team = ctx(&root, &["--owner", "research and development"]);
    let pair = ctx(&root, &["--owner", "Ada Lovelace and Alan Turing"]);
    let part = ctx(&root, &["--owner", "Research"]);
    remove_test_root(&root)?;

    assert_eq!(paths(&team?)?, ["questions/team.md"]);
    assert_eq!(paths(&pair?)?, ["questions/shared.md"]);
    assert_eq!(paths(&part?)?, ["questions/team.md"]);
    Ok(())
}

/// An owner that links a person record, alone or beside other names, matches that person's
/// `name` and each of their `aliases`, compared whole and word for word, however the words are
/// spaced; a part of either matches nothing.
#[test]
fn owner_filter_matches_a_linked_persons_name_or_alias() -> Result<()> {
    let root = test_root("linked-name")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "people/ada.md",
        "---\nname: Ada Lovelace\naliases: [Augusta Ada King]\n---\n# Profile\n",
    )?;
    write(
        &root,
        "questions/engine.md",
        "---\ntype: question\nstatus: open\nowner: \"[[people/ada]] and Alan Turing\"\n---\n\
         Which engine?\n",
    )?;
    let name = ctx(&root, &["--owner", "ada lovelace"]);
    let alias = ctx(&root, &["--owner", "Augusta Ada King"]);
    let spaced = ctx(&root, &["--owner", "Ada  Lovelace"]);
    let other = ctx(&root, &["--owner", "Alan Turing"]);
    let part = ctx(&root, &["--owner", "Augusta"]);
    remove_test_root(&root)?;

    assert_eq!(paths(&name?)?, ["questions/engine.md"]);
    assert_eq!(paths(&alias?)?, ["questions/engine.md"]);
    assert_eq!(paths(&spaced?)?, ["questions/engine.md"]);
    assert_eq!(paths(&other?)?, ["questions/engine.md"]);
    assert_eq!(paths(&part?)?, Vec::<String>::new());
    Ok(())
}

/// A linked owner's path, file name and link target each compare as a name does: in any case by
/// lowercase, letters outside ASCII included. Each query below matches one record through one
/// of the three alone: `PEOPLE/ÉMILIE` reaches `[[émilie]]` by its path, `ÉMILIE` reaches
/// `[[people/émilie]]` by its file name, and `TEAMS/ZOË` reaches a folder note's link by its
/// target, which is neither its path nor its file name.
#[test]
fn owner_filter_matches_a_linked_path_file_name_and_target_in_any_case() -> Result<()> {
    let root = test_root("linked-target-case")?;
    write(
        &root,
        "ctx.toml",
        "version = 1\nfolder_notes = [\"index.md\"]\n",
    )?;
    write(
        &root,
        "people/émilie.md",
        "---\nname: Émilie du Châtelet\n---\n# Profile\n",
    )?;
    write(
        &root,
        "teams/zoë/index.md",
        "---\nname: Lens Team\n---\n# Team\n",
    )?;
    for (path, revisit_by, owner) in [
        ("questions/lens.md", "2999-01-01", "[[émilie]]"),
        ("questions/mirror.md", "2999-01-02", "[[people/émilie]]"),
        ("questions/notes.md", "2999-01-03", "[[teams/zoë]]"),
    ] {
        write(
            &root,
            path,
            &format!(
                "---\ntype: question\nstatus: open\nrevisit_by: {revisit_by}\nowner: \"{owner}\"\n\
                 ---\nWhich lens?\n"
            ),
        )?;
    }
    let file_name = ctx(&root, &["--owner", "ÉMILIE"]);
    let path = ctx(&root, &["--owner", "PEOPLE/ÉMILIE"]);
    let target = ctx(&root, &["--owner", "TEAMS/ZOË"]);
    remove_test_root(&root)?;

    assert_eq!(
        paths(&file_name?)?,
        ["questions/lens.md", "questions/mirror.md"]
    );
    assert_eq!(paths(&path?)?, ["questions/lens.md", "questions/mirror.md"]);
    assert_eq!(paths(&target?)?, ["questions/notes.md"]);
    Ok(())
}

/// A name matches in any case, letters outside ASCII included, in the whole owner field and
/// in each name it joins.
#[test]
fn owner_filter_matches_a_name_in_any_case_beyond_ascii() -> Result<()> {
    let root = test_root("unicode-case")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "questions/solo.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-01\nowner: Émilie du Châtelet\n\
         ---\nWhich lens?\n",
    )?;
    write(
        &root,
        "questions/shared.md",
        "---\ntype: question\nstatus: open\nrevisit_by: 2999-01-02\n\
         owner: Alan Turing and Émilie du Châtelet\n---\nWhich mirror?\n",
    )?;
    let upper = ctx(&root, &["--owner", "ÉMILIE DU CHÂTELET"]);
    remove_test_root(&root)?;

    assert_eq!(
        paths(&upper?)?,
        ["questions/solo.md", "questions/shared.md"]
    );
    Ok(())
}

/// An open item's title is the record's text, which can quote anyone. `ctx open` prints it
/// without its control characters (`CSI 2J`, `BEL`, the C1 `CSI`); what followed each stays.
#[test]
fn piped_open_output_carries_none_of_the_tree_s_controls() -> Result<()> {
    let root = test_root("no-control")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "decisions/renew.md",
        "---\ntype: decision\nstatus: open\ntitle: \"Renew \\e[2J\\a the \\u009b31mcontract\"\n---\nOpen.\n",
    )?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "open"])
        .output()
        .context("running ctx open");
    remove_test_root(&root)?;
    let output = output?;

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}");
    assert!(
        stdout.contains("Renew [2J the 31mcontract"),
        "the open item is missing: {stdout:?}"
    );
    let controls: Vec<char> = stdout
        .chars()
        .filter(|character| character.is_control() && !matches!(character, '\t' | '\n'))
        .collect();
    assert_eq!(controls, Vec::<char>::new(), "{stdout:?}");
    Ok(())
}

/// Yesterday's date in UTC, the clock `ctx open` reads.
fn yesterday() -> Result<NaiveDate> {
    Utc::now()
        .date_naive()
        .checked_sub_days(Days::new(1))
        .context("yesterday is a date")
}

/// The calendar pointer of the meeting `meetings_tree` writes as `status`: the series
/// `EVENT-WEEKLY` and its instance on `date`.
fn meeting_source(date: NaiveDate) -> String {
    format!(
        "gcal:team@example.com/EVENT-WEEKLY_{}T170000Z",
        date.format("%Y%m%d")
    )
}

/// A tree holding one meeting dated `date` in each status the ingest writes, `open` among them,
/// each at `meetings/<status>.md`, and one open question.
fn meetings_tree(date: NaiveDate) -> Result<PathBuf> {
    let root = test_root("meetings")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    for status in ["scheduled", "open", "held", "cancelled", "unconfirmed"] {
        write(
            &root,
            &format!("meetings/{status}.md"),
            &format!(
                "---\ntype: meeting\nstatus: {status}\ntitle: Weekly sync\ndate: {date}\n\
                 source: {}\ntier: 3\n---\nThe invite named Ada Lovelace.\n",
                meeting_source(date)
            ),
        )?;
    }
    write(
        &root,
        "questions/venue.md",
        "---\ntype: question\nstatus: open\nowner: Grace Hopper\n---\nWhich venue?\n",
    )?;
    Ok(root)
}

/// `--kind meeting` lists a meeting whose date passed while it is still `scheduled`, with what
/// a pass that settles it reads: its path, the hash a guarded write of it names, its status,
/// its date and the pointers it cites.
#[test]
fn kind_meeting_lists_a_passed_meeting_still_scheduled() -> Result<()> {
    use sha2::Digest as _;
    let date = yesterday()?;
    let root = meetings_tree(date)?;
    let outcome = (|| -> Result<_> {
        let response = ctx(&root, &["--kind", "meeting"])?;
        let bytes = std::fs::read(root.join("meetings/scheduled.md"))?;
        Ok((response, format!("{:x}", sha2::Sha256::digest(bytes))))
    })();
    remove_test_root(&root)?;
    let (response, sha256) = outcome?;

    let scheduled = response
        .pointer("/data/items")
        .and_then(Value::as_array)
        .context("open items are missing")?
        .iter()
        .find(|item| item.get("path").and_then(Value::as_str) == Some("meetings/scheduled.md"))
        .with_context(|| format!("the scheduled meeting is not listed: {response}"))?;
    for (field, expected) in [
        ("kind", serde_json::json!("meeting")),
        ("status", serde_json::json!("scheduled")),
        ("date", serde_json::json!(date.to_string())),
        ("sources", serde_json::json!([meeting_source(date)])),
        ("sha256", serde_json::json!(sha256)),
    ] {
        assert_eq!(
            scheduled.get(field),
            Some(&expected),
            "{field}: {scheduled}"
        );
    }
    Ok(())
}

/// `--kind meeting` lists the meetings still `open` or `scheduled` and nothing else: no meeting
/// a source showed `held` or `cancelled`, none already `unconfirmed`, and no open question.
#[test]
fn kind_meeting_lists_no_held_cancelled_or_unconfirmed_meeting() -> Result<()> {
    let root = meetings_tree(yesterday()?)?;
    let response = ctx(&root, &["--kind", "meeting"]);
    remove_test_root(&root)?;

    let mut listed = paths(&response?)?;
    listed.sort();
    assert_eq!(listed, ["meetings/open.md", "meetings/scheduled.md"]);
    Ok(())
}

/// Without `--kind`, `ctx open` lists what it always listed: the open question, and no meeting,
/// whatever its status, with no `date`, `source` or `sources` field added to its items.
#[test]
fn open_without_a_kind_lists_no_meeting() -> Result<()> {
    let root = meetings_tree(yesterday()?)?;
    let response = ctx(&root, &[]);
    remove_test_root(&root)?;
    let response = response?;

    assert_eq!(paths(&response)?, ["questions/venue.md"]);
    let item = response
        .pointer("/data/items/0")
        .and_then(Value::as_object)
        .with_context(|| format!("no item: {response}"))?;
    assert!(!item.contains_key("date"), "{response}");
    assert!(!item.contains_key("source"), "{response}");
    assert!(!item.contains_key("sources"), "{response}");
    Ok(())
}

/// `--kind` takes `meeting` or `standing` alone: any other kind is a usage error that names the
/// ones it takes.
#[test]
fn kind_refuses_any_kind_but_meeting_or_standing() -> Result<()> {
    let root = meetings_tree(yesterday()?)?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "open", "--kind", "decision"])
        .output()
        .context("running ctx open");
    remove_test_root(&root)?;
    let output = output?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("[possible values: meeting, standing]"),
        "{stderr}"
    );
    Ok(())
}

/// The text listing of a meeting names its date where an item names its deadline, and each
/// pointer it cites.
#[test]
fn kind_meeting_text_names_each_meeting_s_date_and_source() -> Result<()> {
    let date = yesterday()?;
    let root = meetings_tree(date)?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let output = binary()
        .args(["--memory", tree, "open", "--kind", "meeting"])
        .output()
        .context("running ctx open");
    remove_test_root(&root)?;
    let output = output?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let when = format!("[meeting] {}", date.format("%a %Y-%m-%d"));
    assert_eq!(stdout.matches(&when).count(), 2, "{stdout}");
    let source = format!("     source {}", meeting_source(date));
    assert_eq!(stdout.matches(&source).count(), 2, "{stdout}");
    assert!(!stdout.contains("no date"), "{stdout}");
    Ok(())
}

/// `--kind meeting` names, in `sources`, the frontmatter's source strings as written: its
/// top-level `source`, then the `source` of each of its `quotes`, each once (its `sources` list
/// is the next test's). A meeting that cites its sources only under `quotes`, as notes and a
/// transcript kept on one record do, names those; one that writes none names none.
#[test]
fn kind_meeting_names_the_source_strings_of_its_frontmatter() -> Result<()> {
    let root = test_root("meeting-sources")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "meetings/both.md",
        "---\ntype: meeting\nstatus: scheduled\ndate: 2026-11-06\n\
         source: gmail:invite-1\ntier: 3\nquotes:\n  - quote: \"Weekly sync\"\n\
         \x20   source: gmail:invite-1\n  - quote: \"we agreed to ship\"\n\
         \x20   source: drive:notes-1\n  - quote: \"ship it\"\n    source: drive:transcript-1\n\
         ---\nThe invite, the notes and the transcript.\n",
    )?;
    write(
        &root,
        "meetings/quotes-only.md",
        "---\ntype: meeting\nstatus: open\ndate: 2026-11-07\ntier: 3\nquotes:\n\
         \x20 - quote: \"we met\"\n    source: slack:C0EXAMPLE01/1\n\
         \x20 - quote: \"notes attached\"\n    source: drive:notes-2\n---\nA message and notes.\n",
    )?;
    write(
        &root,
        "meetings/none.md",
        "---\ntype: meeting\nstatus: open\ndate: 2026-11-08\n---\nNo source.\n",
    )?;
    let tree = root.to_str().context("test tree path is not valid UTF-8")?;
    let response = ctx(&root, &["--kind", "meeting"]);
    let text = binary()
        .args(["--memory", tree, "open", "--kind", "meeting"])
        .output()
        .context("running ctx open");
    remove_test_root(&root)?;
    let (response, text) = (response?, text?);

    let mut sources: Vec<(String, Value)> = response
        .pointer("/data/items")
        .and_then(Value::as_array)
        .context("open items are missing")?
        .iter()
        .map(|item| {
            let path = item.get("path").and_then(Value::as_str).unwrap_or_default();
            (
                path.to_owned(),
                item.get("sources").cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
    sources.sort_by(|first, second| first.0.cmp(&second.0));
    assert_eq!(
        sources,
        [
            (
                "meetings/both.md".to_owned(),
                serde_json::json!(["gmail:invite-1", "drive:notes-1", "drive:transcript-1"])
            ),
            ("meetings/none.md".to_owned(), serde_json::json!([])),
            (
                "meetings/quotes-only.md".to_owned(),
                serde_json::json!(["slack:C0EXAMPLE01/1", "drive:notes-2"])
            ),
        ]
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    for line in [
        "     source gmail:invite-1",
        "     source drive:notes-1",
        "     source drive:transcript-1",
        "     source slack:C0EXAMPLE01/1",
        "     source drive:notes-2",
    ] {
        assert_eq!(
            stdout.lines().filter(|shown| *shown == line).count(),
            1,
            "{stdout}"
        );
    }
    assert_eq!(stdout.matches("     source ").count(), 5, "{stdout}");
    Ok(())
}

/// `sources` names the pointers of a meeting's structured `sources:` list too, after its
/// top-level `source`: the `pointer` or `source` of each entry, and never its tier or a note
/// written beside it, even one written as a string.
#[test]
fn kind_meeting_names_the_pointers_of_its_sources_list() -> Result<()> {
    let root = test_root("meeting-sources-list")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    write(
        &root,
        "meetings/listed.md",
        "---\ntype: meeting\nstatus: scheduled\ndate: 2026-11-06\nsource: gmail:invite-9\n\
         sources:\n  - pointer: drive:transcript-9\n    tier: \"3\"\n\
         \x20   note: the generated transcript\n  - source: slack:C0EXAMPLE01/9\n    tier: \"2\"\n\
         ---\nThe invite, the transcript and a message.\n",
    )?;
    let response = ctx(&root, &["--kind", "meeting"]);
    remove_test_root(&root)?;
    let response = response?;

    assert_eq!(
        response.pointer("/data/items/0/sources"),
        Some(&serde_json::json!([
            "gmail:invite-9",
            "drive:transcript-9",
            "slack:C0EXAMPLE01/9"
        ])),
        "{response}"
    );
    Ok(())
}

/// `--kind meeting` lists the meetings by date, oldest first and an undated one last, whatever
/// their `revisit_by` or `due`: those order open items, not meetings.
#[test]
fn kind_meeting_lists_the_meetings_by_date() -> Result<()> {
    let root = test_root("meeting-order")?;
    write(&root, "ctx.toml", "version = 1\n")?;
    for (path, front) in [
        (
            "meetings/a-late.md",
            "date: 2026-11-20\nrevisit_by: 2000-01-01\n",
        ),
        ("meetings/b-undated.md", "revisit_by: 2000-01-02\n"),
        (
            "meetings/c-early.md",
            "date: 2026-11-01\nrevisit_by: 2999-01-01\n",
        ),
        ("meetings/d-middle.md", "date: 2026-11-10\n"),
    ] {
        write(
            &root,
            path,
            &format!("---\ntype: meeting\nstatus: scheduled\n{front}---\nA meeting.\n"),
        )?;
    }
    let response = ctx(&root, &["--kind", "meeting"]);
    remove_test_root(&root)?;

    assert_eq!(
        paths(&response?)?,
        [
            "meetings/c-early.md",
            "meetings/d-middle.md",
            "meetings/a-late.md",
            "meetings/b-undated.md"
        ]
    );
    Ok(())
}
