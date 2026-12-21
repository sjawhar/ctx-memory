use super::*;

#[test]
fn a_message_the_tree_cites_is_held_whole_whatever_the_rule_says() -> Result<()> {
    let root = scratch("kept-cited")?;
    share(&DataDir::new(root.join("data")))?;
    let cited = tables(&built(&root, "cited", &kept(&[BOT])?)?)?;
    remove_scratch(&root)?;

    assert_eq!(cited, (owned(&[PERSON, BOT, BOT]), owned(&[COMMIT])));
    Ok(())
}

/// A tree citation of a named thread retains its otherwise-dropped reply, not unrelated replies.
#[test]
fn a_cited_named_thread_retains_its_dropped_reply() -> Result<()> {
    let root = scratch("kept-cited-thread")?;
    let data = DataDir::new(root.join("data"));
    let unrelated = "github:example-org/tasks#9/comment/4";
    let mut cited_reply = comment(BOT, "ci[bot]", "a related reply");
    cited_reply.thread = Some(PERSON.to_owned());
    let mut other_reply = comment(unrelated, "ci[bot]", "an unrelated reply");
    other_reply.thread = Some("github:example-org/tasks#9".to_owned());
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[comment(PERSON, "ada", "person"), cited_reply, other_reply],
    )?;
    let store = built(&root, "cited", &kept(&[PERSON])?)?;
    let (whole, noted) = tables(&store)?;
    assert!(whole.contains(&BOT.to_owned()), "cited thread's reply");
    assert_eq!(
        noted,
        owned(&[unrelated]),
        "control: unrelated reply is noted"
    );
    drop(store);
    remove_scratch(&root)
}

/// A citation written after the index was built can name a message the index noted then. The
/// next load holds it whole, with the rows a rebuild under that citation stores for it, and a
/// read of it then reads no window. Control: a load whose tree cites nothing leaves it noted.
#[test]
fn a_load_holds_whole_a_noted_message_the_tree_now_cites() -> Result<()> {
    let root = scratch("kept-cited-later")?;
    share(&DataDir::new(root.join("data")))?;
    let rebuilt = built(&root, "rebuilt", &kept(&[BOT])?)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let uncited = built(&root, "ruled", &kept(&[])?)?;
    let noted_while_uncited = tables(&uncited)?.1;
    drop(uncited);
    let cited = built(&root, "ruled", &kept(&[BOT])?)?;
    let (whole, noted) = tables(&cited)?;
    let before = share_reads(&root);
    let found = reads(&cited, BOT)?;
    let after = share_reads(&root);
    let (held, expected) = (rows_of(&cited, BOT)?, rows_of(&rebuilt, BOT)?);
    let answers = reads(&rebuilt, BOT)?;
    drop((cited, rebuilt));
    remove_scratch(&root)?;

    assert!(
        noted_while_uncited.contains(&BOT.to_owned()),
        "control: a load whose tree cites nothing keeps the comment noted: {noted_while_uncited:?}"
    );
    assert!(
        whole.contains(&BOT.to_owned()) && !noted.contains(&BOT.to_owned()),
        "the cited comment is still noted: whole {whole:?}, noted {noted:?}"
    );
    assert_eq!(held, expected, "the comment's rows differ from a rebuild's");
    assert_eq!(
        expected.len(),
        2,
        "control: the rebuild holds both versions"
    );
    assert_eq!(found, answers);
    assert_eq!(
        after, before,
        "a read of the cited comment read its windows"
    );
    Ok(())
}

/// A noted message the tree now cites whose window cannot be read stays noted, and the load
/// that could not hold it whole still answers every other read; the next load once the window
/// can be read holds it whole.
#[test]
fn a_cited_note_whose_window_cannot_be_read_stays_noted_and_the_load_answers() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = scratch("kept-cited-unreadable")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let records = data
        .windows()
        .join("20261025T100000Z-0000")
        .join("records.jsonl");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
    let unreadable = std::fs::read(&records).is_err();
    let loaded = built(&root, "ruled", &kept(&[BOT])?).and_then(|store| {
        let noted = tables(&store)?.1;
        let person = store.get(&pointer(PERSON)?)?.map(|found| found.text);
        Ok((noted, person))
    });
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;
    let later = built(&root, "ruled", &kept(&[BOT])?).and_then(|store| tables(&store));
    remove_scratch(&root)?;

    assert!(
        unreadable,
        "control: the window's records can still be read"
    );
    let (noted, person) = loaded?;
    assert!(
        noted.contains(&BOT.to_owned()),
        "the comment left its notes without its body: {noted:?}"
    );
    assert_eq!(person.as_deref(), Some("looks fine"));
    let (whole, noted) = later?;
    assert!(
        whole.contains(&BOT.to_owned()) && !noted.contains(&BOT.to_owned()),
        "the next load did not hold the comment whole: whole {whole:?}, noted {noted:?}"
    );
    Ok(())
}

/// A tree under `root/tree` with [`RULE`]'s GitHub source reading the share in `root/data`, and
/// two records, one of which cites [`BOT`].
fn tree_citing_the_bot(root: &Path) -> Result<std::path::PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
            root.join("data").display()
        ),
    )?;
    std::fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    std::fs::write(
        tree.join("decisions/cites.md"),
        format!("---\ntype: decision\nstatus: open\n---\nThe bot said so in {BOT}.\n"),
    )?;
    std::fs::write(
        tree.join("decisions/plain.md"),
        "---\ntype: decision\nstatus: open\n---\nNothing cited here.\n",
    )?;
    Ok(tree)
}

/// A load reads the citations of the records whose text changed since the index last held them
/// whole, and of no other: after a first load notes every record's digest, a second load with a
/// fresh context, as each command starts with, reads no record's citations.
#[test]
fn a_second_load_reads_no_unchanged_records_citations() -> Result<()> {
    use crate::context::{citation_probe, Context};
    let root = scratch("kept-digests")?;
    share(&DataDir::new(root.join("data")))?;
    let tree = tree_citing_the_bot(&root)?;
    let state = root.join("state");
    let load = || -> Result<(usize, usize, Vec<String>)> {
        let context = Context::open_isolated(&tree, &state)?;
        citation_probe::reset();
        let store = Store::load(context.data()?, context.state()?, &Keep::of(&context)?)?;
        let read = citation_probe::read();
        let digests = store
            .conn
            .prepare("SELECT path FROM cited_record ORDER BY path")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok((read, context.tree.docs.len(), digests))
    };
    let first = load();
    let second = load();
    remove_scratch(&root)?;

    let (first_read, records, first_digests) = first?;
    let (second_read, _, second_digests) = second?;
    assert!(records >= 3, "control: the tree's records, {records}");
    assert_eq!(
        first_read, records,
        "control: the first load reads every record's citations"
    );
    assert_eq!(
        first_digests.len(),
        records,
        "every record's digest is noted"
    );
    assert_eq!(second_digests, first_digests);
    assert_eq!(
        second_read, 0,
        "a second load must read no unchanged record's citations"
    );
    Ok(())
}

/// A `ctx resolve` whose load finds no usable index rebuilds it holding whole what the tree
/// cites, as a server's start does, though the take it runs from reads no citation when the
/// index is usable. It runs as the server runs it: the take, then the run with the tree given
/// back. Control: the rule is in force, so the person's comment is whole and the commit noted.
#[test]
fn a_resolve_that_rebuilds_the_index_holds_whole_what_the_tree_cites() -> Result<()> {
    use crate::context::Context;
    use crate::output::Sink;
    let root = scratch("kept-resolve-rebuild")?;
    share(&DataDir::new(root.join("data")))?;
    let tree = tree_citing_the_bot(&root)?;
    let resolved = (|| -> Result<(String, Vec<String>, Vec<String>)> {
        let context = Context::open_isolated(&tree, &root.join("state"))?;
        anyhow::ensure!(
            Store::needs_rebuild(context.state()?)?,
            "control: the index is already usable, so this test proves nothing"
        );
        let argv = ["--json", "resolve", PERSON].map(str::to_owned);
        let taken = crate::cli::take(&crate::cli::parse_argv(&argv)?, &context, &[])
            .context("ctx resolve took nothing of the tree")??;
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        crate::cli::run_taken(
            taken,
            &|| false,
            true,
            &mut Sink::new(&mut stdout, &mut stderr),
        )?;
        let (whole, noted) = tables(&Store::load(
            context.data()?,
            context.state()?,
            &Keep::without_citations(&context),
        )?)?;
        Ok((String::from_utf8(stdout)?, whole, noted))
    })();
    remove_scratch(&root)?;

    let (stdout, whole, noted) = resolved?;
    assert!(
        stdout.contains("looks fine"),
        "ctx resolve did not answer with the comment: {stdout}"
    );
    assert!(
        whole.contains(&PERSON.to_owned()) && noted.contains(&COMMIT.to_owned()),
        "control: the rule is not in force: whole {whole:?}, noted {noted:?}"
    );
    assert!(
        whole.contains(&BOT.to_owned()) && !noted.contains(&BOT.to_owned()),
        "the rebuild noted the message the tree cites: whole {whole:?}, noted {noted:?}"
    );
    Ok(())
}

/// A rebuild never notes a message the tree cites, by its pointer or by its thread: [`Keep`]
/// holds it whole as the replay meets it, before any later step could. Control: with nothing
/// cited, the same rebuild notes both.
#[test]
fn a_rebuild_never_notes_a_cited_message() -> Result<()> {
    use crate::store::note_probe;
    const THREADED: &str = "github:example-org/tasks#8/comment/21";
    const THREAD: &str = "github:example-org/tasks#8";
    let root = scratch("kept-never-noted")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let mut threaded = comment(THREADED, "ci[bot]", "lint passed on the other item");
    threaded.thread = Some(THREAD.to_owned());
    window(&data, "20261025T130000Z-0000", at(13), &[threaded])?;
    let rebuild = |label: &str, cited: &[&str]| -> Result<(BTreeSet<String>, bool)> {
        let state = root.join(label);
        let store = Store::rebuild(&data, &StateDir::new(state.clone()), &kept(cited)?)?;
        Ok((note_probe::noted_under(&state), store.rebuilt().is_some()))
    };
    let uncited = rebuild("uncited", &[]);
    let cited = rebuild("cited", &[BOT, THREAD]);
    remove_scratch(&root)?;

    let (uncited, was_rebuilt) = uncited?;
    assert!(was_rebuilt, "control: a rebuild");
    assert!(
        uncited.contains(BOT) && uncited.contains(THREADED),
        "control: with nothing cited both are noted: {uncited:?}"
    );
    let (cited, _) = cited?;
    assert!(
        cited.contains(COMMIT),
        "control: the rebuild notes what nothing cites: {cited:?}"
    );
    assert!(
        !cited.contains(BOT),
        "a message cited by its pointer was noted: {cited:?}"
    );
    assert!(
        !cited.contains(THREADED),
        "a message of a cited thread was noted: {cited:?}"
    );
    Ok(())
}
