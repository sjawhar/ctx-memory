//! The mirror job's row policies: what of a server record, its links, citations and files, and of
//! the vectors and their hashes, a user holding only `ctx_syncer` may and may not write.

use anyhow::{Context as _, Result};

use super::super::harness::{
    allowed, link_row, names, record, refused, revision, TestDb, CONFIG_REVISION,
};

/// An insert of a reviewed record that carries a vector hash.
const INSERT_HASHED_RECORD: &str = "INSERT INTO record (path, raw, sha256, origin, revision_id,
                                       derive_version, frontmatter, s_title, s_quote,
                                       s_statement, s_aliases, s_attributes, s_body,
                                       embed_sha256, embed_model)
  VALUES ('schemas/hashed.json', 'text', '\\x00', 'reviewed', 1, 1, '{}', '', '', '', '', '', '',
          '\\x0a', 'm')";

#[test]
fn ctx_syncer_cannot_write_a_server_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_cannot_write_a_server_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let syncer = db.as_role("ctx_syncer")?;
    refused(&syncer, &record("notes/written.md", "server", 1))?;
    refused(
        &syncer,
        "UPDATE record SET origin = 'server' WHERE path = 'rules.md'",
    )?;
    refused(&syncer, &revision(2, "write"))?;
    // A server record is not among the rows the syncer may change, so these change nothing.
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE record SET raw = 'taken' WHERE path = 'notes/server.md'"
        )?,
        0
    );
    assert_eq!(
        allowed(&syncer, "DELETE FROM record WHERE path = 'notes/server.md'")?,
        0
    );
    let raw: String = db.admin()?.blocking(|client| {
        Ok(client
            .query_one("SELECT raw FROM record WHERE path = 'notes/server.md'", &[])?
            .get(0))
    })?;
    assert_eq!(raw, "text of notes/server.md");

    // Control: in a database of its own whose ctx_syncer_origins admits every origin, the same
    // write passes, so the policy's origins are what refused it, not a missing grant.
    let mut control = TestDb::new("ctx_syncer_cannot_write_a_server_record")?
        .context("the test server was there a moment ago")?;
    control.migrate()?;
    control.seed()?;
    let loose = control.as_role("ctx_syncer")?;
    control.admin()?.blocking(|client| {
        client.batch_execute(
            "ALTER POLICY ctx_syncer_origins ON record USING (true) WITH CHECK (true)",
        )
    })?;
    assert_eq!(
        allowed(&loose, &record("notes/written.md", "server", 1))?,
        1
    );
    Ok(())
}

/// A link and a citation of the server record and of the reviewed record [`TestDb::seed`]
/// writes, so an update and a delete have rows of each to reach.
fn seed_hanging_rows(db: &TestDb) -> Result<()> {
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "{}; {}; {}; {}",
            link_row("notes/server.md", 0, "rules.md"),
            link_row("rules.md", 0, "notes/server.md"),
            cite_row("notes/server.md", "echo:1"),
            cite_row("rules.md", "echo:9"),
        ))
    })
}

/// An insert of a citation of `pointer` by the record at `path`.
fn cite_row(path: &str, pointer: &str) -> String {
    format!(
        "INSERT INTO record_cite (record_id, pointer, thread_key)
           SELECT id, '{pointer}', 'thread' FROM record WHERE path = '{path}'"
    )
}

/// The condition that picks the rows of the record at `path` by `column`.
fn of(column: &str, path: &str) -> String {
    format!("{column} = (SELECT id FROM record WHERE path = '{path}')")
}

/// The id of the record at `path`, as a SQL expression.
fn id_of(path: &str) -> String {
    format!("(SELECT id FROM record WHERE path = '{path}')")
}

#[test]
fn ctx_syncer_repoints_a_server_records_link_and_changes_nothing_else() -> Result<()> {
    let Some(mut db) =
        TestDb::new("ctx_syncer_repoints_a_server_records_link_and_changes_nothing_else")?
    else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    seed_hanging_rows(&db)?;
    let syncer = db.as_role("ctx_syncer")?;
    let server = of("source_id", "notes/server.md");
    let reviewed = of("source_id", "rules.md");
    let target_of_server_link = |db: &TestDb| -> Result<Vec<String>> {
        Ok(names(
            &db.admin()?,
            &format!(
                "SELECT t.path FROM link l JOIN record t ON t.id = l.target_id WHERE l.{server}"
            ),
            &[],
        )?
        .into_iter()
        .collect())
    };

    // A reviewed change moves the resolution of a server record's link: the syncer re-points it.
    let repoint = format!(
        "UPDATE link SET target_id = {} WHERE {server}",
        id_of("people/example.md")
    );
    assert_eq!(allowed(&syncer, &repoint)?, 1);
    assert_eq!(target_of_server_link(&db)?, ["people/example.md"]);

    // It changes nothing else of a link: not its text, its place or its owner, on any record.
    refused(
        &syncer,
        &format!("UPDATE link SET target_text = 'taken' WHERE {server}"),
    )?;
    refused(
        &syncer,
        &format!("UPDATE link SET target_text = 'changed' WHERE {reviewed}"),
    )?;
    refused(
        &syncer,
        &format!(
            "UPDATE link SET source_id = {} WHERE {reviewed}",
            id_of("notes/server.md")
        ),
    )?;
    refused(
        &syncer,
        &format!("UPDATE link SET ordinal = 5 WHERE {reviewed}"),
    )?;
    // A server record's links are neither added nor taken away.
    refused(&syncer, &link_row("notes/server.md", 1, "rules.md"))?;
    assert_eq!(
        allowed(&syncer, &format!("DELETE FROM link WHERE {server}"))?,
        0
    );
    let kept: Vec<String> = names(
        &db.admin()?,
        &format!("SELECT target_text FROM link WHERE {server}"),
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(kept, ["first"]);

    // Control: a reviewed record's links are added and taken away, so the record's origin is
    // what refused those writes, not a missing grant.
    assert_eq!(
        allowed(&syncer, &link_row("rules.md", 1, "notes/server.md"))?,
        1
    );
    let removed = format!("DELETE FROM link WHERE {reviewed} AND ordinal = 1");
    assert_eq!(allowed(&syncer, &removed)?, 1);

    // Control: in a database of its own without ctx_syncer_resolve, the grant alone re-points
    // no server record's link, so that policy is what admits the update.
    let mut control =
        TestDb::new("ctx_syncer_repoints_a_server_records_link_and_changes_nothing_else")?
            .context("the test server was there a moment ago")?;
    control.migrate()?;
    control.seed()?;
    seed_hanging_rows(&control)?;
    let without = control.as_role("ctx_syncer")?;
    control
        .admin()?
        .blocking(|client| client.batch_execute("DROP POLICY ctx_syncer_resolve ON link"))?;
    assert_eq!(allowed(&without, &repoint)?, 0);
    assert_eq!(target_of_server_link(&control)?, ["rules.md"]);
    Ok(())
}

/// An insert of the vector of the text `hash` under `model`.
fn vector_row(hash: &str, model: &str) -> String {
    format!(
        "INSERT INTO embedding (text_sha256, model, v)
           VALUES ('{hash}', '{model}', array_fill(0.5, ARRAY[3072])::vector)"
    )
}

/// The vectors are the server's and the fetch's. A policy over the records that carry a text's
/// hash would check a claim the mirror job makes itself: it could set the hash on a record of
/// its own, store the vector, and take the hash off again in the same transaction, leaving the
/// vector of a server record's text stored by it.
#[test]
fn ctx_syncer_stores_no_embedding() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_stores_no_embedding")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute(
            "UPDATE record SET embed_sha256 = '\\x0a', embed_model = 'm' WHERE path = 'rules.md';
             UPDATE record SET embed_sha256 = '\\x0b', embed_model = 'm' WHERE path = 'notes/server.md';",
        )
    })?;
    let syncer = db.as_role("ctx_syncer")?;
    // Its own record's text, a server record's text, and a text no record carries.
    for (hash, model) in [("\\x0a", "m"), ("\\x0b", "m"), ("\\x0c", "another-model")] {
        refused(&syncer, &vector_row(hash, model))?;
    }
    refused(&syncer, "UPDATE embedding SET model = model")?;

    // The three steps that a policy over the records' hashes would admit: take the hash of a
    // server record's text onto a record of its own, store the vector, and put the hash back.
    // Each of the first two is refused on its own: the hash by the row policy on records, which
    // lets the mirror job clear a hash but never set one, and the vector for want of any grant
    // on the vectors.
    refused(
        &syncer,
        "UPDATE record SET embed_sha256 = '\\x0b' WHERE path = 'rules.md'",
    )?;
    refused(&syncer, &vector_row("\\x0b", "m"))?;
    let hash: Vec<String> = names(
        &db.admin()?,
        "SELECT encode(embed_sha256, 'hex') FROM record WHERE path = 'rules.md'",
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(hash, ["0a"], "the record's hash moved");
    let stored: Vec<String> = names(&db.admin()?, "SELECT model FROM embedding", &[])?
        .into_iter()
        .collect();
    assert!(stored.is_empty(), "a vector was stored: {stored:?}");

    // Control: with the grant and the policy design v12 gave it, the same insert passes.
    let mut control = TestDb::new("ctx_syncer_stores_no_embedding")?
        .context("the test server was there a moment ago")?;
    control.migrate()?;
    control.seed()?;
    let loose = control.as_role("ctx_syncer")?;
    control.admin()?.blocking(|client| {
        client.batch_execute(
            "UPDATE record SET embed_sha256 = '\\x0a', embed_model = 'm' WHERE path = 'rules.md';
             GRANT INSERT ON embedding TO ctx_syncer;
             CREATE POLICY ctx_syncer_origins ON embedding FOR INSERT TO ctx_syncer
               WITH CHECK (EXISTS (SELECT 1 FROM record r
                                    WHERE r.embed_sha256 = embedding.text_sha256
                                      AND r.embed_model = embedding.model
                                      AND r.origin IN ('reviewed', 'entities')));",
        )
    })?;
    assert_eq!(allowed(&loose, &vector_row("\\x0a", "m"))?, 1);

    // Control: the server stores a vector, whatever record carries its text.
    let writer = db.as_role("ctx_writer")?;
    assert_eq!(allowed(&writer, &vector_row("\\x0b", "m"))?, 1);
    Ok(())
}

/// The vector hash of a record says which text a stored vector belongs to, and only the server
/// sets it. The mirror job writes its records without one, and when it changes the text of a
/// record the server already embedded, it clears the old text's hash in the same write, so the
/// server's fill loop embeds the record again.
#[test]
fn ctx_syncer_clears_a_stale_vector_hash_and_never_sets_one() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_clears_a_stale_vector_hash_and_never_sets_one")?
    else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let embed = |db: &TestDb| {
        db.admin()?.blocking(|client| {
            client.batch_execute(
                "UPDATE record SET embed_sha256 = '\\x0a', embed_model = 'm'
                  WHERE path IN ('rules.md', 'notes/server.md')",
            )
        })
    };
    embed(&db)?;
    let syncer = db.as_role("ctx_syncer")?;
    let keep_hash = "UPDATE record SET raw = 'newer rules' WHERE path = 'rules.md'";
    let clear_hash = "UPDATE record SET raw = 'new rules', embed_sha256 = NULL, embed_model = NULL
                       WHERE path = 'rules.md'";
    let set_hash =
        "UPDATE record SET embed_sha256 = '\\x0a', embed_model = 'm' WHERE path = 'rules.md'";

    // Changing the text of an embedded record of its own and keeping the old text's hash.
    refused(&syncer, keep_hash)?;
    // Changing the text and clearing the hash.
    assert_eq!(allowed(&syncer, clear_hash)?, 1);
    let stored: Vec<String> = names(
        &db.admin()?,
        "SELECT raw || ' ' || coalesce(encode(embed_sha256, 'hex'), 'none') || ' '
                || coalesce(embed_model, 'none')
           FROM record WHERE path = 'rules.md'",
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(stored, ["new rules none none"]);
    // Setting a hash, or a model alone, on its record that now has none.
    refused(&syncer, set_hash)?;
    refused(
        &syncer,
        "UPDATE record SET embed_model = 'm' WHERE path = 'rules.md'",
    )?;
    // An insert that carries a hash.
    refused(&syncer, INSERT_HASHED_RECORD)?;
    // A plain insert and a delete of its own record.
    assert_eq!(
        allowed(&syncer, &record("schemas/plain.json", "reviewed", 1))?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "DELETE FROM record WHERE path = 'schemas/plain.json'"
        )?,
        1
    );
    // A server record is not among its rows, even for an update that would clear its hash.
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE record SET raw = 'taken', embed_sha256 = NULL, embed_model = NULL
              WHERE path = 'notes/server.md'"
        )?,
        0
    );

    // Control: in a database of its own whose ctx_syncer_origins checks a written row's origin
    // alone, keeping the hash and setting one both land, so the hash clause is what refused
    // them.
    let mut control = TestDb::new("ctx_syncer_clears_a_stale_vector_hash_and_never_sets_one")?
        .context("the test server was there a moment ago")?;
    control.migrate()?;
    control.seed()?;
    embed(&control)?;
    let loose = control.as_role("ctx_syncer")?;
    control.admin()?.blocking(|client| {
        client.batch_execute(
            "ALTER POLICY ctx_syncer_origins ON record
               WITH CHECK (origin IN ('reviewed', 'entities'))",
        )
    })?;
    assert_eq!(allowed(&loose, keep_hash)?, 1);
    assert_eq!(allowed(&loose, set_hash)?, 1);
    Ok(())
}

#[test]
fn ctx_syncer_cannot_write_a_server_records_citations() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_cannot_write_a_server_records_citations")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    seed_hanging_rows(&db)?;
    let syncer = db.as_role("ctx_syncer")?;
    let server = of("record_id", "notes/server.md");
    let reviewed = of("record_id", "rules.md");

    refused(&syncer, &cite_row("notes/server.md", "echo:2"))?;
    let changed = format!("UPDATE record_cite SET thread_key = 'taken' WHERE {server}");
    assert_eq!(allowed(&syncer, &changed)?, 0);
    let removed = format!("DELETE FROM record_cite WHERE {server}");
    assert_eq!(allowed(&syncer, &removed)?, 0);
    refused(
        &syncer,
        &format!(
            "UPDATE record_cite SET {} WHERE {reviewed}",
            of("record_id", "notes/server.md")
        ),
    )?;
    let kept: Vec<String> = names(
        &db.admin()?,
        &format!("SELECT pointer FROM record_cite WHERE {server}"),
        &[],
    )?
    .into_iter()
    .collect();
    assert_eq!(kept, ["echo:1"]);

    // Control: the same writes to a reviewed record's citations are taken.
    assert_eq!(allowed(&syncer, &cite_row("rules.md", "echo:2"))?, 1);
    let changed = format!("UPDATE record_cite SET thread_key = 'changed' WHERE {reviewed}");
    assert_eq!(allowed(&syncer, &changed)?, 2);
    let removed = format!("DELETE FROM record_cite WHERE {reviewed} AND pointer = 'echo:2'");
    assert_eq!(allowed(&syncer, &removed)?, 1);
    Ok(())
}

#[test]
fn ctx_syncer_cannot_write_the_files_of_another_kind_of_revision() -> Result<()> {
    let Some(mut db) =
        TestDb::new("ctx_syncer_cannot_write_the_files_of_another_kind_of_revision")?
    else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "{}; {}",
            revision(7, "write"),
            revision(8, "entities")
        ))
    })?;
    let syncer = db.as_role("ctx_syncer")?;
    // The files of the server's write and of the load: refused.
    refused(&syncer, &revision_file(7, "notes/server.md"))?;
    refused(&syncer, &revision_file(1, "notes/server.md"))?;
    // A server record's file is refused in a revision of the syncer's own kind too.
    refused(&syncer, &revision_file(8, "notes/server.md"))?;
    // Control: the files of a configuration copy and of an entity page are taken.
    assert_eq!(
        allowed(&syncer, &revision_file(CONFIG_REVISION, "rules.md"))?,
        1
    );
    assert_eq!(
        allowed(&syncer, &revision_file(CONFIG_REVISION, "ctx.toml"))?,
        1
    );
    assert_eq!(allowed(&syncer, &revision_file(8, "people/example.md"))?, 1);

    // Control: in a database of its own whose policy checks only the revision's kind, the
    // server record's file is taken, so the record's origin is what refused it.
    let mut control = TestDb::new("ctx_syncer_cannot_write_the_files_of_another_kind_of_revision")?
        .context("the test server was there a moment ago")?;
    control.migrate()?;
    control.seed()?;
    control
        .admin()?
        .blocking(|client| client.batch_execute(&revision(8, "entities")))?;
    let loose = control.as_role("ctx_syncer")?;
    control.admin()?.blocking(|client| {
        client.batch_execute(
            "ALTER POLICY ctx_syncer_origins ON revision_file
               WITH CHECK (EXISTS (SELECT 1 FROM revision v
                                    WHERE v.id = revision_file.revision_id
                                      AND v.kind IN ('config', 'entities')))",
        )
    })?;
    assert_eq!(allowed(&loose, &revision_file(8, "notes/server.md"))?, 1);
    Ok(())
}

/// An insert of the file at `path` of revision `revision`.
fn revision_file(revision: i64, path: &str) -> String {
    format!(
        "INSERT INTO revision_file (revision_id, path, after_raw, diff)
           VALUES ({revision}, '{path}', 'text', '+text')"
    )
}
