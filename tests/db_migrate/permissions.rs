//! The grants of each group role, and the row behavior of a user that holds that role alone.

use anyhow::{ensure, Context as _, Result};
use ctx_memory::db::migrate;

use super::harness::{
    allowed, editing_memberships, names, record, refused, revision, TestDb, SCHEMA,
};

mod catalog;
mod syncer;

#[test]
fn ctx_writer_writes_a_server_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_writer_writes_a_server_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let writer = db.as_role("ctx_writer")?;
    catalog::check(&writer, "ctx_writer")?;
    allowed(&writer, "SELECT nextval('revision_id_seq')")?;
    assert_eq!(allowed(&writer, &revision(2, "write"))?, 1);
    assert_eq!(allowed(&writer, &record("notes/new.md", "server", 2))?, 1);
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT n.id, 0, 'server', s.id FROM record n, record s
                WHERE n.path = 'notes/new.md' AND s.path = 'notes/server.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO record_cite (record_id, pointer, thread_key)
               SELECT id, 'echo:1', 'echo:1' FROM record WHERE path = 'notes/new.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO revision_file (revision_id, path, after_sha256, after_raw, diff)
               VALUES (2, 'notes/new.md', '\\x00', 'text', '+text')"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "UPDATE graph_head SET revision_id = 2")?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "UPDATE record SET raw = 'changed' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "UPDATE marker SET body = '{\"window\": \"w2\"}'")?,
        1
    );
    assert_eq!(
        allowed(
            &writer,
            "UPDATE marker_page SET body = '{\"window\": \"w2\"}'"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "INSERT INTO marker_event (caller, route, body) VALUES ('ingest', '/v1/marker/advance', '{}')")?,
        1
    );
    assert_eq!(
        allowed(&writer, "INSERT INTO embedding (text_sha256, model, v) VALUES ('\\x01', 'm', array_fill(0.5, ARRAY[3072])::vector)")?,
        1
    );
    // A live resolve's record, which carries no window.
    assert_eq!(
        allowed(
            &writer,
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json)
               VALUES ('echo:live', 'v1', 'echo', 'echo', 'main', 'echo:live', now(), now(), now(), '{}')"
        )?,
        1
    );
    assert_eq!(
        allowed(&writer, "DELETE FROM record WHERE path = 'notes/new.md'")?,
        1
    );

    for write in [
        "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                    fetched_at, last_seen, json, window_id)
           VALUES ('echo:2', 'v1', 'echo', 'echo', 'main', 'echo:2', now(), now(), now(), '{}', 'w1')",
        "UPDATE source_record SET last_seen = now()",
        "INSERT INTO fetch_window (id, generated_at) VALUES ('w2', now())",
        "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', true)",
        "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)",
        "UPDATE config_state SET git_commit = 'c2'",
        "UPDATE config_state SET fenced_by = 'writer'",
        "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('other', 1, 'c1')",
    ] {
        refused(&writer, write)?;
    }
    Ok(())
}

#[test]
fn ctx_syncer_writes_reviewed_and_entities_records() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_syncer_writes_reviewed_and_entities_records")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let syncer = db.as_role("ctx_syncer")?;
    catalog::check(&syncer, "ctx_syncer")?;
    let paths = names(&syncer, "SELECT path FROM record", &[])?;
    assert!(
        paths.contains("notes/server.md"),
        "the syncer reads every record: {paths:?}"
    );

    allowed(&syncer, "SELECT nextval('revision_id_seq')")?;
    assert_eq!(allowed(&syncer, &revision(2, "config"))?, 1);
    assert_eq!(allowed(&syncer, &revision(3, "entities"))?, 1);
    assert_eq!(
        allowed(&syncer, &record("schemas/commitment.json", "reviewed", 2))?,
        1
    );
    assert_eq!(
        allowed(&syncer, &record("orgs/example.md", "entities", 3))?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE record SET raw = 'new rules' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "DELETE FROM record WHERE path = 'people/example.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT o.id, 0, 'server', s.id FROM record o, record s
                WHERE o.path = 'orgs/example.md' AND s.path = 'notes/server.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO revision_file (revision_id, path, after_sha256, after_raw, diff)
               VALUES (3, 'orgs/example.md', '\\x00', 'text', '+text')"
        )?,
        1
    );
    assert_eq!(
        allowed(&syncer, "UPDATE graph_head SET revision_id = 3")?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 2)"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE config_state SET git_commit = 'c2', blocked = NULL"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &syncer,
            "UPDATE mirror_position SET revision_id = 3, git_commit = 'c3' WHERE branch = 'main'"
        )?,
        1
    );
    refused(&syncer, "UPDATE config_state SET fenced_by = 'syncer'")?;
    refused(&syncer, "UPDATE config_state SET restoring = true")?;
    // No record of the syncer's origins carries this hash, so its vector is not the syncer's.
    refused(&syncer, "INSERT INTO embedding (text_sha256, model, v) VALUES ('\\x01', 'm', array_fill(0.5, ARRAY[3072])::vector)")?;
    Ok(())
}

#[test]
fn a_widened_grant_fails_the_permission_check() -> Result<()> {
    let Some(mut db) = TestDb::new("a_widened_grant_fails_the_permission_check")? else {
        return Ok(());
    };
    let mut widened = migrate::embedded();
    widened
        .iter_mut()
        .find(|migration| migration.name == "0004_roles.sql")
        .context("no roles migration")?
        .sql
        .push_str("\nGRANT UPDATE (blocked) ON config_state TO ctx_restorer;\n");
    let (user, password) = db.user("widened")?;
    let grant = [("ctx_restorer".to_owned(), user.clone())];
    let applied =
        editing_memberships(|| migrate::migrate_with(&db.admin()?, &widened, &grant, &[]))?;
    ensure!(applied == SCHEMA);
    let restorer = db.signed_in(&user, &password)?;
    let error = catalog::check(&restorer, "ctx_restorer")
        .err()
        .context("a widened grant passed the permission check")?;
    let message = format!("{error:#}");
    assert_eq!(
        message, "ctx_restorer: extra grants [\"UPDATE config_state.blocked\"]; missing grants []",
        "{message}"
    );
    Ok(())
}

#[test]
fn a_grant_on_an_unprobed_column_fails_the_permission_check() -> Result<()> {
    let Some(mut db) = TestDb::new("a_grant_on_an_unprobed_column_fails_the_permission_check")?
    else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let admin = db.admin()?;
    let reader = db.as_role("ctx_reader")?;
    catalog::check(&reader, "ctx_reader")?;
    refused(&reader, "UPDATE mirror_position SET at = now()")?;
    allowed(&admin, "GRANT UPDATE (at) ON mirror_position TO ctx_reader")?;
    assert_eq!(
        allowed(&reader, "UPDATE mirror_position SET at = now()")?,
        1
    );
    let error = catalog::check(&reader, "ctx_reader")
        .err()
        .context("UPDATE on mirror_position.at escaped the permission check")?;
    assert!(
        error.to_string().contains("mirror_position.at"),
        "{error:#}"
    );
    Ok(())
}

#[test]
fn the_syncer_has_no_grant_on_embedding() -> Result<()> {
    let Some(mut db) = TestDb::new("the_syncer_has_no_grant_on_embedding")? else {
        return Ok(());
    };
    db.migrate()?;
    let admin = db.admin()?;
    let syncer = db.as_role("ctx_syncer")?;
    refused(&syncer, "SELECT model FROM embedding")?;
    catalog::check(&syncer, "ctx_syncer")?;

    for privilege in ["SELECT", "INSERT"] {
        allowed(
            &admin,
            &format!("GRANT {privilege} ON embedding TO ctx_syncer"),
        )?;
        let error = catalog::check(&syncer, "ctx_syncer")
            .err()
            .with_context(|| format!("{privilege} on embedding escaped the permission check"))?;
        assert!(
            error
                .to_string()
                .contains(&format!("{privilege} embedding")),
            "{error:#}"
        );
        allowed(
            &admin,
            &format!("REVOKE {privilege} ON embedding FROM ctx_syncer"),
        )?;
    }
    catalog::check(&syncer, "ctx_syncer")
}

#[test]
fn ctx_fetcher_writes_source_records_and_no_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_fetcher_writes_source_records_and_no_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let fetcher = db.as_role("ctx_fetcher")?;
    catalog::check(&fetcher, "ctx_fetcher")?;
    assert_eq!(
        allowed(
            &fetcher,
            "INSERT INTO fetch_window (id, generated_at) VALUES ('w2', now())"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &fetcher,
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json, window_id)
               VALUES ('echo:1', 'v1', 'echo', 'echo', 'main', 'echo:1', now(), now(), now(), '{}', 'w2')
               ON CONFLICT DO NOTHING"
        )?,
        1
    );
    assert_eq!(
        allowed(&fetcher, "UPDATE source_record SET last_seen = now() WHERE pointer = 'echo:1' AND version = 'v1'")?,
        1
    );
    for verbatim in ["true", "false"] {
        assert_eq!(
            allowed(
                &fetcher,
                &format!(
                    "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', {verbatim})
                       ON CONFLICT (source) DO UPDATE SET verbatim = excluded.verbatim"
                )
            )?,
            1
        );
    }
    let vector = pgvector::Vector::from(vec![0.25_f32; 3072]);
    let stored = fetcher.blocking(|client| {
        client.execute(
            "INSERT INTO embedding (text_sha256, model, v) VALUES ($1, $2, $3)",
            &[&vec![1_u8, 2, 3], &"example-model", &vector],
        )
    })?;
    assert_eq!(stored, 1);
    allowed(&fetcher, "SELECT count(*) FROM record")?;

    refused(&fetcher, &record("notes/fetched.md", "server", 1))?;
    refused(&fetcher, &revision(2, "write"))?;
    refused(&fetcher, "UPDATE graph_head SET revision_id = 1")?;
    refused(&fetcher, "UPDATE marker SET body = '{}'")?;
    refused(&fetcher, "UPDATE source_record SET json = '{}'")?;
    refused(&fetcher, "DELETE FROM source_record")?;
    refused(
        &fetcher,
        "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)",
    )?;
    Ok(())
}

#[test]
fn ctx_reader_reads_and_writes_nothing() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_reader_reads_and_writes_nothing")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let reader = db.as_role("ctx_reader")?;
    catalog::check(&reader, "ctx_reader")?;
    assert_eq!(names(&reader, "SELECT path FROM record", &[])?.len(), 3);
    Ok(())
}

#[test]
fn ctx_replayer_writes_config_and_mirror_position() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_replayer_writes_config_and_mirror_position")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let replayer = db.as_role("ctx_replayer")?;
    catalog::check(&replayer, "ctx_replayer")?;
    assert_eq!(
        allowed(
            &replayer,
            "INSERT INTO config_file (path, raw, revision_id) VALUES ('rules.md', 'one', 1)"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE config_file SET raw = 'two' WHERE path = 'rules.md'"
        )?,
        1
    );
    assert_eq!(
        allowed(&replayer, "DELETE FROM config_file WHERE path = 'rules.md'")?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE config_state SET git_commit = 'c2', blocked = '[]'"
        )?,
        1
    );
    assert_eq!(
        allowed(&replayer, "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('mirror-shadow', 1, 'c1')")?,
        1
    );
    assert_eq!(
        allowed(
            &replayer,
            "UPDATE mirror_position SET git_commit = 'c3' WHERE branch = 'main'"
        )?,
        1
    );

    refused(&replayer, "UPDATE config_state SET fenced_by = 'replayer'")?;
    refused(&replayer, "UPDATE config_state SET restoring = true")?;
    refused(&replayer, &revision(2, "replay"))?;
    refused(&replayer, &record("notes/replayed.md", "server", 1))?;
    refused(&replayer, "UPDATE graph_head SET revision_id = 1")?;
    refused(&replayer, "DELETE FROM mirror_position")?;
    refused(&replayer, "SELECT setval('revision_id_seq', 5)")?;
    Ok(())
}

#[test]
fn ctx_restorer_clears_restoring_and_nothing_else() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_restorer_clears_restoring_and_nothing_else")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute("UPDATE config_state SET fenced_by = 'restore', restoring = true")
    })?;
    let restorer = db.as_role("ctx_restorer")?;
    catalog::check(&restorer, "ctx_restorer")?;
    assert_eq!(
        allowed(&restorer, "UPDATE config_state SET restoring = false")?,
        1
    );
    allowed(&restorer, "SELECT setval('revision_id_seq', 42)")?;
    assert_eq!(
        allowed(&restorer, "UPDATE marker SET body = '{\"window\": \"w9\"}'")?,
        1
    );
    assert_eq!(
        allowed(
            &restorer,
            "UPDATE marker_page SET body = '{\"window\": \"w9\"}'"
        )?,
        1
    );
    assert_eq!(
        allowed(
            &restorer,
            "UPDATE mirror_position SET revision_id = 1, git_commit = 'c9' WHERE branch = 'main'"
        )?,
        1
    );

    refused(&restorer, "UPDATE config_state SET fenced_by = NULL")?;
    refused(&restorer, "UPDATE config_state SET git_commit = 'c9'")?;
    refused(&restorer, "UPDATE config_state SET blocked = '[]'")?;
    let state: (Option<String>, bool) = db.admin()?.blocking(|client| {
        let row = client.query_one("SELECT fenced_by, restoring FROM config_state", &[])?;
        Ok((row.get(0), row.get(1)))
    })?;
    assert_eq!(state, (Some("restore".to_owned()), false));
    Ok(())
}
