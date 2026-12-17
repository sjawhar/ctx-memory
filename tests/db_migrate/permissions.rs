//! The permission matrix: every read and write a role could try, and the rights of each group
//! role, tried as a user that holds that role alone.

use anyhow::{ensure, Context as _, Result};
use ctx_memory::db::migrate;
use ctx_memory::db::Db;

use super::harness::{
    allowed, editing_memberships, names, record, refused, refused_privilege, revision, rolled_back,
    TestDb, CONFIG_REVISION, SCHEMA, TABLES,
};

mod syncer;

/// The privilege to insert a record with a vector hash, without a row: a row policy reads no
/// row it is not given, so this asks for the column grant alone.
const INSERT_NO_HASHED_RECORD: &str = "INSERT INTO record (path, raw, sha256, origin, revision_id,
                                          derive_version, frontmatter, s_title, s_quote,
                                          s_statement, s_aliases, s_attributes, s_body,
                                          embed_sha256, embed_model)
  SELECT path, raw, sha256, origin, revision_id, derive_version, frontmatter, s_title, s_quote,
         s_statement, s_aliases, s_attributes, s_body, embed_sha256, embed_model
    FROM record WHERE false";

/// Every read and write a role could try, each labelled, against the rows [`TestDb::seed`]
/// writes. Each is a statement the database's owner may run, so a role refused it is refused
/// for want of a privilege or a policy, never for a mistake in the statement.
fn surface() -> Vec<(String, String)> {
    let mut statements: Vec<(String, String)> = Vec::new();
    for table in TABLES {
        statements.push((
            format!("read {table}"),
            format!("SELECT count(*) FROM {table}"),
        ));
        statements.push((
            format!("delete {table}"),
            format!("DELETE FROM {table} WHERE false"),
        ));
        statements.push((
            format!("truncate {table}"),
            format!("TRUNCATE {table} CASCADE"),
        ));
    }
    let window = |window: &str| {
        format!(
            "INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json{columns})
               VALUES ('echo:surface', 'v1', 'echo', 'echo', 'main', 'echo:surface', now(), now(),
                       now(), '{{}}'{window})",
            columns = if window.is_empty() { "" } else { ", window_id" },
        )
    };
    let link = |source: &str, target: &str| {
        format!(
            "INSERT INTO link (source_id, ordinal, target_text, target_id)
               SELECT s.id, 9, 'surface', t.id FROM record s, record t
                WHERE s.path = '{source}' AND t.path = '{target}'"
        )
    };
    let cite = |path: &str| {
        format!(
            "INSERT INTO record_cite (record_id, pointer, thread_key)
               SELECT id, 'echo:surface', 'echo:surface' FROM record WHERE path = '{path}'"
        )
    };
    let file = |revision: i64| {
        format!(
            "INSERT INTO revision_file (revision_id, path, diff) VALUES ({revision}, 'surface.md', '')"
        )
    };
    let embedding = "INSERT INTO embedding (text_sha256, model, v)
                       VALUES ('\\x09', 'm', array_fill(0.5, ARRAY[3072])::vector)";
    for (label, sql) in [
        ("insert schema_migration", "INSERT INTO schema_migration (version, sha256) VALUES (99, 'x')".to_owned()),
        ("update schema_migration", "UPDATE schema_migration SET sha256 = sha256 WHERE false".to_owned()),
        ("insert revision of kind write", revision(90, "write")),
        ("insert revision of kind config", revision(91, "config")),
        ("update revision", "UPDATE revision SET subject = subject WHERE false".to_owned()),
        ("insert graph_head", "INSERT INTO graph_head (revision_id) VALUES (1) ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update graph_head", "UPDATE graph_head SET revision_id = revision_id WHERE false".to_owned()),
        ("insert record of origin server", record("notes/surface.md", "server", 1)),
        ("insert record of origin reviewed", record("schemas/surface.json", "reviewed", 1)),
        ("update record", "UPDATE record SET raw = raw WHERE false".to_owned()),
        ("insert record with a vector hash", INSERT_NO_HASHED_RECORD.to_owned()),
        ("update record vector hash", "UPDATE record SET embed_sha256 = embed_sha256 WHERE false".to_owned()),
        ("insert link of a reviewed record", link("rules.md", "notes/server.md")),
        ("insert link of a server record", link("notes/server.md", "rules.md")),
        ("update link target", "UPDATE link SET target_id = target_id WHERE false".to_owned()),
        ("update link text", "UPDATE link SET target_text = target_text WHERE false".to_owned()),
        ("insert record_cite of a reviewed record", cite("rules.md")),
        ("insert record_cite of a server record", cite("notes/server.md")),
        ("update record_cite", "UPDATE record_cite SET thread_key = thread_key WHERE false".to_owned()),
        ("insert revision_file of a config revision", file(CONFIG_REVISION)),
        ("insert revision_file of a load revision", file(1)),
        ("update revision_file", "UPDATE revision_file SET diff = diff WHERE false".to_owned()),
        ("insert config_file", "INSERT INTO config_file (path, raw, revision_id) VALUES ('ctx.toml', '', 1)".to_owned()),
        ("update config_file", "UPDATE config_file SET raw = raw WHERE false".to_owned()),
        ("insert config_state", "INSERT INTO config_state (git_commit) VALUES ('c') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("insert config_state with fenced_by", "INSERT INTO config_state (git_commit, fenced_by) VALUES ('c', 'f') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("insert config_state with restoring", "INSERT INTO config_state (git_commit, restoring) VALUES ('c', true) ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update config_state git_commit", "UPDATE config_state SET git_commit = git_commit WHERE false".to_owned()),
        ("update config_state blocked", "UPDATE config_state SET blocked = blocked WHERE false".to_owned()),
        ("update config_state fenced_by", "UPDATE config_state SET fenced_by = fenced_by WHERE false".to_owned()),
        ("update config_state restoring", "UPDATE config_state SET restoring = restoring WHERE false".to_owned()),
        ("insert mirror_position", "INSERT INTO mirror_position (branch, revision_id, git_commit) VALUES ('surface', 1, 'c')".to_owned()),
        ("update mirror_position", "UPDATE mirror_position SET git_commit = git_commit WHERE false".to_owned()),
        ("insert marker", "INSERT INTO marker (body) VALUES ('{}') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update marker", "UPDATE marker SET body = body WHERE false".to_owned()),
        ("insert marker_page", "INSERT INTO marker_page (body) VALUES ('{}') ON CONFLICT (one) DO NOTHING".to_owned()),
        ("update marker_page", "UPDATE marker_page SET body = body WHERE false".to_owned()),
        ("insert marker_event", "INSERT INTO marker_event (caller, route, body) VALUES ('c', 'r', '{}')".to_owned()),
        ("update marker_event", "UPDATE marker_event SET body = body WHERE false".to_owned()),
        ("insert fetch_window", "INSERT INTO fetch_window (id, generated_at) VALUES ('w9', now())".to_owned()),
        ("update fetch_window", "UPDATE fetch_window SET generated_at = generated_at WHERE false".to_owned()),
        ("insert source_record without a window", window("")),
        ("insert source_record in a window", window(", 'w1'")),
        ("update source_record last_seen", "UPDATE source_record SET last_seen = last_seen WHERE false".to_owned()),
        ("update source_record json", "UPDATE source_record SET json = json WHERE false".to_owned()),
        ("insert source_declaration", "INSERT INTO source_declaration (source, verbatim) VALUES ('echo', true)".to_owned()),
        ("update source_declaration", "UPDATE source_declaration SET verbatim = verbatim WHERE false".to_owned()),
        ("insert embedding", embedding.to_owned()),
        ("update embedding", "UPDATE embedding SET model = model WHERE false".to_owned()),
        ("next revision id", "SELECT nextval('revision_id_seq')".to_owned()),
        ("set revision id", "SELECT setval('revision_id_seq', 1000)".to_owned()),
    ] {
        statements.push((label.to_owned(), sql));
    }
    statements
}

/// The reads of every table, which each of the four roles a workload signs in with holds.
fn reads() -> Vec<String> {
    TABLES.iter().map(|table| format!("read {table}")).collect()
}

/// Checks that `role` may run exactly the statements of [`surface`] that `allowed` labels and
/// is refused every other for want of a privilege or a policy. Each statement runs first as
/// the database's owner, so a statement that is wrong in itself fails the check instead of
/// passing as a refusal. Every statement is rolled back.
fn check_surface(owner: &Db, role: &Db, allowed: &[String]) -> Result<()> {
    let statements = surface();
    for label in allowed {
        ensure!(
            statements.iter().any(|(known, _)| known == label),
            "the surface has no statement labelled {label:?}"
        );
    }
    let mut wrong = Vec::new();
    for (label, sql) in &statements {
        rolled_back(owner, sql).with_context(|| format!("the owner could not run {label:?}"))?;
        let outcome = rolled_back(role, sql);
        match (allowed.contains(label), outcome) {
            (true, Ok(_)) => {}
            (true, Err(error)) => wrong.push(format!("{label}: refused: {error:#}")),
            (false, Ok(rows)) => wrong.push(format!("{label}: taken ({rows} rows)")),
            (false, Err(error)) if refused_privilege(&error) => {}
            (false, Err(error)) => wrong.push(format!("{label}: failed otherwise: {error:#}")),
        }
    }
    ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// The labels of [`surface`] that each group role may run.
fn may(role: &str) -> Vec<String> {
    let mut allowed: Vec<String> = match role {
        "ctx_writer" | "ctx_fetcher" | "ctx_syncer" | "ctx_reader" => reads(),
        "ctx_replayer" => ["config_file", "config_state", "mirror_position"]
            .iter()
            .map(|table| format!("read {table}"))
            .collect(),
        _ => ["marker", "marker_page", "mirror_position", "config_state"]
            .iter()
            .map(|table| format!("read {table}"))
            .collect(),
    };
    let writes: &[&str] = match role {
        "ctx_writer" => &[
            "insert revision of kind write",
            "insert revision of kind config",
            "insert graph_head",
            "update graph_head",
            "insert record of origin server",
            "insert record of origin reviewed",
            "update record",
            "insert record with a vector hash",
            "update record vector hash",
            "delete record",
            "insert link of a reviewed record",
            "insert link of a server record",
            "update link target",
            "update link text",
            "delete link",
            "insert record_cite of a reviewed record",
            "insert record_cite of a server record",
            "update record_cite",
            "delete record_cite",
            "insert revision_file of a config revision",
            "insert revision_file of a load revision",
            "insert marker",
            "update marker",
            "insert marker_page",
            "update marker_page",
            "insert marker_event",
            "insert embedding",
            "insert source_record without a window",
            "next revision id",
        ],
        "ctx_fetcher" => &[
            "insert fetch_window",
            "insert source_record without a window",
            "insert source_record in a window",
            "update source_record last_seen",
            "insert source_declaration",
            "update source_declaration",
            "insert embedding",
        ],
        "ctx_syncer" => &[
            "insert revision of kind config",
            "insert graph_head",
            "update graph_head",
            "insert record of origin reviewed",
            "update record",
            "update record vector hash",
            "delete record",
            "insert link of a reviewed record",
            "update link target",
            "delete link",
            "insert record_cite of a reviewed record",
            "update record_cite",
            "delete record_cite",
            "insert revision_file of a config revision",
            "insert config_file",
            "update config_file",
            "delete config_file",
            "insert config_state",
            "update config_state git_commit",
            "update config_state blocked",
            "insert mirror_position",
            "update mirror_position",
            "next revision id",
        ],
        "ctx_replayer" => &[
            "insert config_file",
            "update config_file",
            "delete config_file",
            "insert config_state",
            "update config_state git_commit",
            "update config_state blocked",
            "insert mirror_position",
            "update mirror_position",
        ],
        "ctx_restorer" => &[
            "next revision id",
            "set revision id",
            "update marker",
            "update marker_page",
            "update mirror_position",
            "update config_state restoring",
        ],
        _ => &[],
    };
    allowed.extend(writes.iter().map(|label| (*label).to_owned()));
    allowed
}

#[test]
fn ctx_writer_writes_a_server_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_writer_writes_a_server_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let writer = db.as_role("ctx_writer")?;
    check_surface(&db.admin()?, &writer, &may("ctx_writer"))?;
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
    check_surface(&db.admin()?, &syncer, &may("ctx_syncer"))?;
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
    db.seed()?;
    let restorer = db.signed_in(&user, &password)?;
    let error = check_surface(&db.admin()?, &restorer, &may("ctx_restorer"))
        .err()
        .context("a widened grant passed the permission check")?;
    let message = format!("{error:#}");
    assert_eq!(
        message, "update config_state blocked: taken (0 rows)",
        "{message}"
    );
    Ok(())
}

#[test]
fn ctx_fetcher_writes_source_records_and_no_record() -> Result<()> {
    let Some(mut db) = TestDb::new("ctx_fetcher_writes_source_records_and_no_record")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let fetcher = db.as_role("ctx_fetcher")?;
    check_surface(&db.admin()?, &fetcher, &may("ctx_fetcher"))?;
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
    // Every read is taken, and every insert, update, delete and truncate of every table, and
    // each use of the revision sequence, is refused.
    check_surface(&db.admin()?, &reader, &may("ctx_reader"))?;
    assert_eq!(may("ctx_reader"), reads());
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
    check_surface(&db.admin()?, &replayer, &may("ctx_replayer"))?;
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
    check_surface(&db.admin()?, &restorer, &may("ctx_restorer"))?;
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
