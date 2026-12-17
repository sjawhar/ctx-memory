//! `ctx db migrate`: the schema it makes, the migrations it applies and refuses, and the
//! memberships it grants and revokes.

use std::collections::BTreeSet;

use anyhow::{ensure, Context as _, Result};
use ctx_memory::db::migrate::{self, Migration};
use ctx_memory::db::{Db, Password, ROLES};
use tokio_postgres::error::SqlState;

use super::harness::{
    allowed, ctx_with, editing_memberships, link_row, membership_lock_holder, memberships, names,
    refused, stderr, stdout, succeeded, unique, TestDb, SCHEMA, TABLES,
};

#[test]
fn migrate_creates_every_table_once() -> Result<()> {
    let Some(db) = TestDb::new("migrate_creates_every_table_once")? else {
        return Ok(());
    };
    assert_eq!(
        succeeded(&db.ctx(&["db", "migrate"])?)?,
        format!("ctx db migrate: schema at {SCHEMA}\n")
    );

    let admin = db.admin()?;
    let applied = |admin: &Db| {
        admin.blocking(|client| {
            Ok(client
                .query("SELECT version, sha256, applied_at::text FROM schema_migration ORDER BY version", &[])?
                .iter()
                .map(|row| (row.get::<_, i32>(0), row.get::<_, String>(1), row.get::<_, String>(2)))
                .collect::<Vec<_>>())
        })
    };
    let once = applied(&admin)?;
    let versions: Vec<i32> = once.iter().map(|(version, _, _)| *version).collect();
    assert_eq!(versions, vec![1, 2, 3, 4]);

    let tables = names(
        &admin,
        "SELECT table_name::text FROM information_schema.tables
          WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
        &[],
    )?;
    assert_eq!(
        tables,
        TABLES.iter().map(|table| (*table).to_owned()).collect()
    );

    let bm25 = names(
        &admin,
        "SELECT i.relname::text FROM pg_index x
           JOIN pg_class i ON i.oid = x.indexrelid
           JOIN pg_am a ON a.oid = i.relam
          WHERE a.amname = 'bm25'",
        &[],
    )?;
    let fields = [
        "title",
        "quote",
        "statement",
        "aliases",
        "attributes",
        "body",
    ];
    assert_eq!(
        bm25,
        fields
            .iter()
            .map(|field| format!("record_s_{field}_bm25"))
            .collect()
    );
    let extensions = names(&admin, "SELECT extname::text FROM pg_extension", &[])?;
    for extension in ["vector", "pg_textsearch", "unaccent"] {
        assert!(
            extensions.contains(extension),
            "no extension {extension}: {extensions:?}"
        );
    }

    assert_eq!(
        succeeded(&db.ctx(&["db", "migrate"])?)?,
        format!("ctx db migrate: schema at {SCHEMA}\n")
    );
    assert_eq!(
        applied(&admin)?,
        once,
        "the second run applied a migration again"
    );
    Ok(())
}

/// The search configuration folds accents as FTS5's tokenizer does, and each of the six BM25
/// indexes scores its own field through it.
#[test]
fn each_search_index_finds_a_word_without_its_accent() -> Result<()> {
    let Some(db) = TestDb::new("each_search_index_finds_a_word_without_its_accent")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let admin = db.admin()?;
    for field in [
        "title",
        "quote",
        "statement",
        "aliases",
        "attributes",
        "body",
    ] {
        // The accented word only in this field of one record, and nowhere else.
        allowed(
            &admin,
            "UPDATE record SET s_title = '', s_quote = '', s_statement = '', s_aliases = '',
                               s_attributes = '', s_body = ''",
        )?;
        allowed(
            &admin,
            &format!("UPDATE record SET s_{field} = 'Café plan' WHERE path = 'notes/server.md'"),
        )?;
        let scores: Vec<(String, f64)> = admin.blocking(|client| {
            client
                .query(
                    &format!(
                        "SELECT path, s_{field} <@> to_bm25query('cafe', 'record_s_{field}_bm25')
                           FROM record ORDER BY 2, path"
                    ),
                    &[],
                )?
                .iter()
                .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, f64>(1)?)))
                .collect()
        })?;
        let (best, score) = scores.first().context("no record scored")?;
        assert_eq!(best, "notes/server.md", "{field}: {scores:?}");
        assert!(
            *score < 0.0,
            "{field}: BM25 scores a match below 0: {scores:?}"
        );
        assert!(
            scores.iter().skip(1).all(|(_, other)| *other == 0.0),
            "{field}: only the accented field matches: {scores:?}"
        );
    }
    Ok(())
}

#[test]
fn a_changed_migration_file_is_refused() -> Result<()> {
    let Some(db) = TestDb::new("a_changed_migration_file_is_refused")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    assert_eq!(migrate::migrate(&admin, &[], &[])?, SCHEMA);

    let mut edited: Vec<Migration> = migrate::embedded();
    let second = edited.get_mut(1).context("no second migration")?;
    second
        .sql
        .push_str("\n-- an edit after the migration was applied\n");
    let error = migrate::migrate_with(&admin, &edited, &[], &[])
        .err()
        .context("an edited applied migration was taken")?;
    let message = format!("{error:#}");
    assert!(
        message.contains("migration 2 (0002_sources.sql)") && message.contains("changed"),
        "{message}"
    );

    // Control: the same copy without the edit is taken, so the edit is what was refused.
    assert_eq!(
        migrate::migrate_with(&admin, &migrate::embedded(), &[], &[])?,
        SCHEMA
    );
    Ok(())
}

#[test]
fn grant_makes_a_user_a_member_and_revoke_removes_it() -> Result<()> {
    let Some(mut db) = TestDb::new("grant_makes_a_user_a_member_and_revoke_removes_it")? else {
        return Ok(());
    };
    let (user, password) = db.user("member")?;
    let granted = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--grant",
        &format!("ctx_writer={user}"),
    ])?;
    assert_eq!(
        succeeded(&granted)?,
        format!("ctx db migrate: schema at {SCHEMA}; granted ctx_reader to {user}; granted ctx_writer to {user}\n")
    );
    let admin = db.admin()?;
    assert_eq!(
        memberships(&admin, &user)?,
        BTreeSet::from(["ctx_reader".to_owned(), "ctx_writer".to_owned()])
    );
    let signed_in = db.signed_in(&user, &password)?;
    allowed(&signed_in, "SELECT count(*) FROM record")?;

    let revoked = db.ctx(&[
        "db",
        "migrate",
        "--revoke",
        &format!("ctx_writer={user}"),
        "--revoke",
        &format!("ctx_reader={user}"),
    ])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_writer from {user}; revoked ctx_reader from {user}\n")
    );
    assert!(memberships(&admin, &user)?.is_empty());
    refused(&signed_in, "SELECT count(*) FROM record")?;
    Ok(())
}

#[test]
fn a_revoke_of_a_role_the_user_lacks_is_no_error() -> Result<()> {
    let Some(mut db) = TestDb::new("a_revoke_of_a_role_the_user_lacks_is_no_error")? else {
        return Ok(());
    };
    let (user, _) = db.user("lacks")?;
    let revoked = db.ctx(&["db", "migrate", "--revoke", &format!("ctx_restorer={user}")])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_restorer from {user}\n")
    );
    assert!(memberships(&db.admin()?, &user)?.is_empty());

    // A user that does not exist holds no membership either.
    let nobody = unique("nobody");
    let revoked = db.ctx(&[
        "db",
        "migrate",
        "--revoke",
        &format!("ctx_restorer={nobody}"),
    ])?;
    assert_eq!(
        succeeded(&revoked)?,
        format!("ctx db migrate: schema at {SCHEMA}; revoked ctx_restorer from {nobody}\n")
    );
    Ok(())
}

#[test]
fn a_grant_of_an_unknown_role_is_refused() -> Result<()> {
    let Some(mut db) = TestDb::new("a_grant_of_an_unknown_role_is_refused")? else {
        return Ok(());
    };
    let (user, _) = db.user("unknown")?;
    for flag in ["--grant", "--revoke"] {
        let refused = db.ctx(&["db", "migrate", flag, &format!("cloudsqlsuperuser={user}")])?;
        assert_eq!(
            refused.status.code(),
            Some(2),
            "{flag}: {}",
            stdout(&refused)
        );
        let message = stderr(&refused);
        assert!(
            message.contains("cloudsqlsuperuser is not one of the roles ctx db migrate grants")
                && ROLES.iter().all(|role| message.contains(role)),
            "{flag}: {message}"
        );
    }
    // The refusal comes before anything is applied.
    let schema: bool = db.admin()?.blocking(|client| {
        Ok(client
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])?
            .get(0))
    })?;
    assert!(!schema, "a refused grant applied the migrations");
    assert!(memberships(&db.admin()?, &user)?.is_empty());
    Ok(())
}

/// Whether the database holds the migration record.
fn has_ledger(db: &Db) -> Result<bool> {
    db.blocking(|client| {
        Ok(client
            .query_one("SELECT to_regclass('schema_migration') IS NOT NULL", &[])?
            .try_get(0)?)
    })
}

#[test]
fn the_library_refuses_an_unknown_role() -> Result<()> {
    let Some(mut db) = TestDb::new("the_library_refuses_an_unknown_role")? else {
        return Ok(());
    };
    let (user, _) = db.user("library")?;
    let admin = db.admin()?;
    // pg_monitor exists on every server, so only ctx's own check can refuse it.
    let unknown = vec![("pg_monitor".to_owned(), user.clone())];
    for (grants, revokes) in [(unknown.clone(), Vec::new()), (Vec::new(), unknown)] {
        let error = editing_memberships(|| migrate::migrate(&admin, &grants, &revokes))
            .err()
            .context("migrate took a role outside the six")?;
        let message = format!("{error:#}");
        assert!(
            message.contains("pg_monitor is not one of the roles ctx db migrate grants"),
            "{message}"
        );
    }
    assert!(
        !has_ledger(&admin)?,
        "a refused grant applied the migrations"
    );
    assert!(memberships(&admin, &user)?.is_empty());

    // Control: one of the six is granted.
    editing_memberships(|| {
        migrate::migrate(&admin, &[("ctx_reader".to_owned(), user.clone())], &[])
    })?;
    assert_eq!(
        memberships(&admin, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

#[test]
fn membership_edits_roll_back_after_a_later_failure() -> Result<()> {
    let Some(mut db) = TestDb::new("membership_edits_roll_back_after_a_later_failure")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, _) = db.user("rollback")?;
    let nobody = unique("nobody");
    let failed = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--grant",
        &format!("ctx_writer={nobody}"),
    ])?;
    assert_eq!(failed.status.code(), Some(2), "{}", stdout(&failed));
    assert!(
        stderr(&failed).contains(&format!("granting ctx_writer to {nobody}")),
        "{}",
        stderr(&failed)
    );
    assert!(
        memberships(&db.admin()?, &user)?.is_empty(),
        "the first grant stayed after the second failed"
    );

    // Control: the first grant alone is taken.
    succeeded(&db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?)?;
    assert_eq!(
        memberships(&db.admin()?, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

#[test]
fn rejects_overlong_membership_without_changing_prefix_user() -> Result<()> {
    let Some(mut db) = TestDb::new("rejects_overlong_membership_without_changing_prefix_user")?
    else {
        return Ok(());
    };
    db.migrate()?;
    // Postgres keeps the first 63 bytes of a longer name, so the longer name would reach this
    // user.
    let mut prefix = unique("prefix");
    while prefix.len() < 63 {
        prefix.push('x');
    }
    db.user_named(&prefix)?;
    let longer = format!("{prefix}y");
    let admin = db.admin()?;
    let long_grant = [("ctx_reader".to_owned(), longer.clone())];

    let error = editing_memberships(|| migrate::migrate(&admin, &long_grant, &[]))
        .err()
        .context("a 64-byte user name was granted a role")?;
    assert!(format!("{error:#}").contains("1 to 63 bytes"), "{error:#}");
    assert!(memberships(&admin, &prefix)?.is_empty());

    editing_memberships(|| {
        migrate::migrate(&admin, &[("ctx_reader".to_owned(), prefix.clone())], &[])
    })?;
    let error = editing_memberships(|| migrate::migrate(&admin, &[], &long_grant))
        .err()
        .context("a 64-byte user name had a role revoked")?;
    assert!(format!("{error:#}").contains("1 to 63 bytes"), "{error:#}");
    let refused = db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={longer}")])?;
    assert_eq!(refused.status.code(), Some(2), "{}", stdout(&refused));
    assert!(
        stderr(&refused).contains("1 to 63 bytes"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(
        memberships(&admin, &prefix)?,
        BTreeSet::from(["ctx_reader".to_owned()]),
        "a refused name changed the user its first 63 bytes name"
    );
    Ok(())
}

#[test]
fn quoted_user_membership_round_trip() -> Result<()> {
    let Some(mut db) = TestDb::new("quoted_user_membership_round_trip")? else {
        return Ok(());
    };
    db.migrate()?;
    let name = format!("{} has \"quotes\" and spaces", unique("odd"));
    db.user_named(&name)?;
    let (bystander, _) = db.user("bystander")?;
    let admin = db.admin()?;

    let granted = db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={name}")])?;
    assert_eq!(
        succeeded(&granted)?,
        format!("ctx db migrate: schema at {SCHEMA}; granted ctx_reader to {name}\n")
    );
    assert_eq!(
        memberships(&admin, &name)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    assert!(memberships(&admin, &bystander)?.is_empty());

    succeeded(&db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={name}")])?)?;
    assert!(memberships(&admin, &name)?.is_empty());
    Ok(())
}

#[test]
fn a_revoke_takes_a_role_granted_by_several_grantors() -> Result<()> {
    let Some(mut db) = TestDb::new("a_revoke_takes_a_role_granted_by_several_grantors")? else {
        return Ok(());
    };
    db.migrate()?;
    // The user first, so it is dropped before the role that granted it a membership.
    let (user, _) = db.user("twice")?;
    let grantor = db.group("grantor")?;
    let admin = db.admin()?;
    editing_memberships(|| {
        admin.blocking(|client| {
            client.batch_execute(&format!(
                "GRANT ctx_reader TO {grantor} WITH ADMIN OPTION;
                 GRANT ctx_reader TO {user} GRANTED BY {grantor};
                 GRANT ctx_reader TO {user};"
            ))
        })
    })?;
    let grants = |admin: &Db| -> Result<i64> {
        admin.blocking(|client| {
            Ok(client
                .query_one(
                    "SELECT count(*) FROM pg_auth_members m
                       JOIN pg_roles r ON r.oid = m.roleid
                       JOIN pg_roles u ON u.oid = m.member
                      WHERE r.rolname = 'ctx_reader' AND u.rolname = $1",
                    &[&user],
                )?
                .try_get(0)?)
        })
    };
    assert_eq!(grants(&admin)?, 2, "the fixture gave two grants");
    succeeded(&db.ctx(&["db", "migrate", "--revoke", &format!("ctx_reader={user}")])?)?;
    assert_eq!(grants(&admin)?, 0, "a grant survived the revoke");
    Ok(())
}

#[test]
fn concurrent_migrations_with_repeatable_read_defaults() -> Result<()> {
    let Some(db) = TestDb::new("concurrent_migrations_with_repeatable_read_defaults")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    admin.blocking(|client| {
        client.batch_execute(&format!(
            "ALTER DATABASE {} SET default_transaction_isolation = 'repeatable read'",
            db.name
        ))
    })?;
    // A migration that holds the lock long enough for the other run to wait for it.
    let migrations = vec![Migration {
        version: 1,
        name: "0001_raced.sql".to_owned(),
        sql: "CREATE TABLE raced (); SELECT pg_sleep(1);".to_owned(),
    }];
    let url = db.url();
    let results = db.admin()?.blocking(|client| {
        // Hold the lock while both runs start, so both wait for it and then take turns.
        let mut holder = client.transaction()?;
        holder.execute("SELECT pg_advisory_xact_lock($1)", &[&migrate::LOCK_KEY])?;
        let runs: Vec<_> = (0..2)
            .map(|_| {
                let url = url.clone();
                let migrations = migrations.clone();
                std::thread::spawn(move || -> Result<u32> {
                    migrate::migrate_with(
                        &Db::connect(&url, Password::InUrl, None)?,
                        &migrations,
                        &[],
                        &[],
                    )
                })
            })
            .collect();
        // Until both runs wait for the lock. The bound is a guard against a hang, not a
        // measure of how long a loaded machine may take to reach the lock.
        let mut waiting = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while waiting != 2 {
            waiting = holder
                .query_one(
                    "SELECT count(*) FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                    &[],
                )?
                .try_get::<_, i64>(0)?;
            ensure!(
                waiting == 2 || std::time::Instant::now() < deadline,
                "the two runs never both waited for the lock within 600 s"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        holder.commit()?;
        runs.into_iter()
            .map(|run| run.join().map_err(|_| anyhow::anyhow!("a run panicked"))?)
            .collect::<Result<Vec<u32>>>()
    })?;
    assert_eq!(results, vec![1, 1]);
    let applied: i64 = admin.blocking(|client| {
        Ok(client
            .query_one("SELECT count(*) FROM schema_migration", &[])?
            .try_get(0)?)
    })?;
    assert_eq!(applied, 1);
    Ok(())
}

#[test]
fn a_failed_migration_leaves_the_ones_before_it_applied() -> Result<()> {
    let Some(mut db) = TestDb::new("a_failed_migration_leaves_the_ones_before_it_applied")? else {
        return Ok(());
    };
    let (user, _) = db.user("kept")?;
    let admin = db.admin()?;
    let mut migrations = vec![
        Migration {
            version: 1,
            name: "0001_first.sql".to_owned(),
            sql: "CREATE TABLE first_table ();".to_owned(),
        },
        Migration {
            version: 2,
            name: "0002_broken.sql".to_owned(),
            sql: "CREATE TABLE second_table (); SELECT 1 / 0;".to_owned(),
        },
    ];
    let error = editing_memberships(|| {
        migrate::migrate_with(
            &admin,
            &migrations,
            &[("ctx_reader".to_owned(), user.clone())],
            &[],
        )
    })
    .err()
    .context("a failing migration was applied")?;
    assert!(
        format!("{error:#}").contains("applying migration 2 (0002_broken.sql)"),
        "{error:#}"
    );
    let tables = names(
        &admin,
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public'",
        &[],
    )?;
    assert_eq!(
        tables,
        BTreeSet::from(["first_table".to_owned(), "schema_migration".to_owned()])
    );
    let versions = names(&admin, "SELECT version::text FROM schema_migration", &[])?;
    assert_eq!(versions, BTreeSet::from(["1".to_owned()]));
    assert!(
        memberships(&admin, &user)?.is_empty(),
        "a run that failed granted its memberships"
    );

    // A corrected migration is applied by the next run.
    if let Some(second) = migrations.get_mut(1) {
        second.sql = "CREATE TABLE second_table ();".to_owned();
    }
    assert_eq!(migrate::migrate_with(&admin, &migrations, &[], &[])?, 2);
    Ok(())
}

#[test]
fn the_link_key_waits_for_the_end_of_the_change() -> Result<()> {
    let Some(db) = TestDb::new("the_link_key_waits_for_the_end_of_the_change")? else {
        return Ok(());
    };
    db.migrate()?;
    db.seed()?;
    let admin = db.admin()?;
    admin.blocking(|client| {
        client.batch_execute(&format!(
            "{}; {}",
            link_row("rules.md", 0, "notes/server.md"),
            link_row("rules.md", 1, "people/example.md")
        ))
    })?;

    // The target first and the link after it, in one change: taken.
    admin.blocking(|client| {
        let mut change = client.transaction()?;
        change.execute("DELETE FROM record WHERE path = 'notes/server.md'", &[])?;
        change.execute("DELETE FROM link WHERE ordinal = 0", &[])?;
        change.commit()
    })?;

    // A delete that leaves a link to its record is taken by the statement and refused at the
    // commit.
    let refused = admin.blocking(|client| {
        let mut change = client.transaction()?;
        change.execute("DELETE FROM record WHERE path = 'people/example.md'", &[])?;
        Ok(change.commit().err())
    })?;
    let error = refused.context("a delete that left a link to its record was committed")?;
    let code = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<tokio_postgres::Error>())
        .and_then(tokio_postgres::Error::code);
    assert_eq!(code, Some(&SqlState::FOREIGN_KEY_VIOLATION), "{error:#}");
    let kept = names(&admin, "SELECT path FROM record", &[])?;
    assert!(kept.contains("people/example.md"), "{kept:?}");

    let key: (String, bool, bool) = admin.blocking(|client| {
        let row = client.query_one(
            "SELECT confdeltype::text, condeferrable, condeferred FROM pg_constraint
              WHERE conrelid = 'link'::regclass AND contype = 'f'
                AND conkey = ARRAY[(SELECT attnum FROM pg_attribute
                                     WHERE attrelid = 'link'::regclass AND attname = 'target_id')]",
            &[],
        )?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    })?;
    assert_eq!(
        key,
        ("a".to_owned(), true, true),
        "NO ACTION, deferrable, deferred"
    );
    Ok(())
}

#[test]
fn migrate_json_names_each_memberships_role_and_user() -> Result<()> {
    let Some(mut db) = TestDb::new("migrate_json_names_each_memberships_role_and_user")? else {
        return Ok(());
    };
    let (user, _) = db.user("json")?;
    let out = succeeded(&db.ctx(&[
        "--json",
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={user}"),
        "--revoke",
        &format!("ctx_writer={user}"),
    ])?)?;
    let value: serde_json::Value = serde_json::from_str(&out)?;
    assert_eq!(
        value.pointer("/command"),
        Some(&serde_json::json!("db migrate"))
    );
    assert_eq!(
        value.pointer("/data/schema"),
        Some(&serde_json::json!(SCHEMA))
    );
    assert_eq!(
        value.pointer("/data/granted"),
        Some(&serde_json::json!([{"role": "ctx_reader", "user": user}]))
    );
    assert_eq!(
        value.pointer("/data/revoked"),
        Some(&serde_json::json!([{"role": "ctx_writer", "user": user}]))
    );
    Ok(())
}

#[test]
fn an_existing_group_role_that_signs_in_is_held_to_nologin() -> Result<()> {
    let Some(roles) = TestDb::new("an_existing_group_role_that_signs_in_is_held_to_nologin")?
    else {
        return Ok(());
    };
    // Roles belong to the whole server; this makes sure the six exist before one is changed.
    roles.migrate()?;
    let db = TestDb::new("an_existing_group_role_that_signs_in_is_held_to_nologin")?
        .context("the test server was there a moment ago")?;
    let logins = db.admin()?.blocking(|client| {
        // In a transaction that is rolled back, so no other test sees the role sign in.
        let mut change = client.transaction()?;
        let can_login = |change: &mut ctx_memory::db::Transaction<'_>| -> Result<bool> {
            Ok(change
                .query_one(
                    "SELECT rolcanlogin FROM pg_roles WHERE rolname = 'ctx_reader'",
                    &[],
                )?
                .try_get(0)?)
        };
        change.batch_execute("ALTER ROLE ctx_reader LOGIN")?;
        // The roles migration grants on the table `ctx db migrate` makes before the first.
        change.batch_execute("CREATE TABLE schema_migration ()")?;
        let before = can_login(&mut change)?;
        for migration in migrate::embedded() {
            change
                .batch_execute(&migration.sql)
                .with_context(|| format!("applying {}", migration.name))?;
        }
        Ok((before, can_login(&mut change)?))
    })?;
    assert_eq!(
        logins,
        (true, false),
        "(signs in before the migrations, after them)"
    );
    Ok(())
}

/// Opens the run's connection, named by an application name of its own; grants `held` to a
/// user of its own in a transaction it keeps open, so the run's grant of the same role waits
/// on that role's lock; starts the run with `grants`; waits until the run's backend is blocked
/// on a lock, and calls `probe` with its pid. The open transaction is then rolled back and the
/// run must finish.
///
/// The run's connection is opened first, so what the test waits for is the run reaching its
/// grant, never a connection. A run that ends without ever blocking fails the test: it edited
/// memberships while another session held the role, so it took no lock. The bound on the wait
/// is a guard against a hang, not a measure of how long a loaded machine may take.
fn while_a_run_waits<T>(
    db: &mut TestDb,
    held: &str,
    grants: &[(String, String)],
    probe: impl FnOnce(&mut ctx_memory::db::Transaction<'_>, i32) -> Result<T>,
) -> Result<T> {
    let (holder_user, _) = db.user("holder")?;
    let name = unique("run");
    let running = Db::connect(
        &format!("{}?application_name={name}", db.url()),
        Password::InUrl,
        None,
    )?;
    let grants = grants.to_vec();
    let admin = db.admin()?;
    // The run's own backend, by its application name, when it is open at all and when it waits
    // for `held`'s own lock. Roles belong to the whole server, so another test's holder can
    // block the run on another role first; this waits for the one `held` names.
    let backend =
        |holder: &mut ctx_memory::db::Transaction<'_>, blocked: bool| -> Result<Option<i32>> {
            let open = "SELECT a.pid FROM pg_stat_activity a
                         WHERE a.application_name = $1 AND $2::text IS NOT NULL";
            let waiting = "SELECT a.pid FROM pg_stat_activity a JOIN pg_locks l ON l.pid = a.pid
                            WHERE a.application_name = $1 AND NOT l.granted
                              AND l.locktype = 'object' AND l.classid = 'pg_authid'::regclass
                              AND l.objid = (SELECT oid FROM pg_roles WHERE rolname = $2)";
            Ok(holder
                .query_opt(if blocked { waiting } else { open }, &[&name, &held])?
                .map(|row| row.try_get(0))
                .transpose()?)
        };
    editing_memberships(|| {
        admin.blocking(|client| {
            let mut holder = client.transaction()?;
            ensure!(
                backend(&mut holder, false)?.is_some(),
                "the run's connection is not open"
            );
            holder.batch_execute(&format!("GRANT {held} TO {holder_user}"))?;
            let run = std::thread::spawn(move || -> Result<u32> {
                migrate::migrate(&running, &grants, &[])
            });
            let mut waiting = None;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
            while waiting.is_none() {
                waiting = backend(&mut holder, true)?;
                if waiting.is_some() || run.is_finished() {
                    break;
                }
                ensure!(
                    std::time::Instant::now() < deadline,
                    "the run neither blocked nor ended within 600 s"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let probed = match waiting {
                Some(pid) => probe(&mut holder, pid),
                None => Err(anyhow::anyhow!(
                    "the run ended while {held} was held by another session, so its membership \
                 edits took no lock"
                )),
            };
            drop(holder);
            let finished = run
                .join()
                .map_err(|_| anyhow::anyhow!("the run panicked"))?;
            let probed = probed.with_context(|| format!("the run ended with {finished:?}"))?;
            ensure!(finished? == SCHEMA);
            Ok(probed)
        })
    })
}

#[test]
fn grants_and_revokes_hold_the_migration_lock() -> Result<()> {
    let Some(mut db) = TestDb::new("grants_and_revokes_hold_the_migration_lock")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, _) = db.user("locked")?;
    let grant = [("ctx_reader".to_owned(), user.clone())];
    let held = while_a_run_waits(&mut db, "ctx_reader", &grant, |holder, pid| {
        Ok(holder
            .query_one(
                "SELECT count(*) FROM pg_locks
                  WHERE pid = $1 AND locktype = 'advisory' AND granted AND objsubid = 1
                    AND ((classid::bigint << 32) | objid::bigint) = $2",
                &[&pid, &migrate::LOCK_KEY],
            )?
            .try_get::<_, i64>(0)?)
    })?;
    assert_eq!(
        held, 1,
        "the run edited memberships without the migration lock"
    );
    assert_eq!(
        memberships(&db.admin()?, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

/// Each grant and revoke locks its role, and roles belong to the whole server, so runs on two
/// databases of one server could each hold the role the other waits for. A run takes its roles
/// in name order, whatever order it was given them in.
#[test]
fn grants_take_their_roles_in_name_order() -> Result<()> {
    let Some(mut db) = TestDb::new("grants_take_their_roles_in_name_order")? else {
        return Ok(());
    };
    db.migrate()?;
    let (user, _) = db.user("ordered")?;
    // Given writer first; ctx_reader comes first by name.
    let grants = [
        ("ctx_writer".to_owned(), user.clone()),
        ("ctx_reader".to_owned(), user.clone()),
    ];
    let reader_held = while_a_run_waits(&mut db, "ctx_writer", &grants, |holder, pid| {
        Ok(holder
            .query_one(
                "SELECT count(*) FROM pg_locks
                  WHERE pid = $1 AND locktype = 'object' AND granted
                    AND classid = 'pg_authid'::regclass
                    AND objid = (SELECT oid FROM pg_roles WHERE rolname = 'ctx_reader')",
                &[&pid],
            )?
            .try_get::<_, i64>(0)?)
    })?;
    assert_eq!(
        reader_held, 1,
        "the run waited for ctx_writer before it took ctx_reader"
    );
    assert_eq!(
        memberships(&db.admin()?, &user)?,
        BTreeSet::from(["ctx_reader".to_owned(), "ctx_writer".to_owned()])
    );
    Ok(())
}

#[test]
fn migrations_out_of_order_are_refused() -> Result<()> {
    let Some(db) = TestDb::new("migrations_out_of_order_are_refused")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    let migration = |version: u32, name: &str, table: &str| Migration {
        version,
        name: name.to_owned(),
        sql: format!("CREATE TABLE {table} ();"),
    };
    let error = migrate::migrate_with(
        &admin,
        &[
            migration(1, "0001_first.sql", "first_table"),
            migration(3, "0003_third.sql", "third_table"),
        ],
        &[],
        &[],
    )
    .err()
    .context("migrations with a gap in their numbers were applied")?;
    assert!(
        format!("{error:#}")
            .contains("migration 3 (0003_third.sql) is out of order; migration 2 comes next"),
        "{error:#}"
    );
    assert!(!has_ledger(&admin)?, "a refused run applied a migration");
    Ok(())
}

#[test]
fn a_grant_to_a_role_that_signs_in_to_nothing_is_refused() -> Result<()> {
    let Some(mut db) = TestDb::new("a_grant_to_a_role_that_signs_in_to_nothing_is_refused")? else {
        return Ok(());
    };
    db.migrate()?;
    let group = db.group("nologin")?;
    // pg_monitor is on every server and signs in to nothing.
    for role in ["pg_monitor", group.as_str()] {
        // Roles belong to the whole server, so the check is that this run changed nothing.
        let before = memberships(&db.admin()?, role)?;
        let refused = db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={role}")])?;
        assert_eq!(
            refused.status.code(),
            Some(2),
            "{role}: {}",
            stdout(&refused)
        );
        assert!(
            stderr(&refused).contains(&format!(
                "{role} signs in to nothing; ctx db migrate grants roles to users that sign in"
            )),
            "{role}: {}",
            stderr(&refused)
        );
        assert_eq!(
            memberships(&db.admin()?, role)?,
            before,
            "{role}'s memberships changed"
        );
    }
    // Control: a user that signs in is granted.
    let (user, _) = db.user("signs_in")?;
    succeeded(&db.ctx(&["db", "migrate", "--grant", &format!("ctx_reader={user}")])?)?;
    assert_eq!(
        memberships(&db.admin()?, &user)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}

/// The command line reads `--grant=ROLE=USER` as well as `--grant ROLE=USER`, and takes its
/// global flags, such as `--json`, between `db` and `migrate` too, so a run spelt any of these
/// ways must wait for every other test's membership edits.
#[test]
fn every_spelling_of_a_migrate_run_takes_the_membership_lock() -> Result<()> {
    for arguments in [
        &["db", "migrate", "--grant=ctx_reader=someone"][..],
        &["db", "migrate", "--revoke=ctx_reader=someone"][..],
        &["db", "--json", "migrate", "--grant=ctx_reader=someone"][..],
    ] {
        let spelling = arguments.join(" ");
        // A listener that accepts the run's connection and says nothing: once it has the
        // connection the run is under way, and it stays so while the test reads the lock.
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("postgres://someone@{}/db", listener.local_addr()?);
        let run = std::thread::spawn(move || ctx_with(&url, &[], arguments));
        let runner = run.thread().id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(
                        !run.is_finished(),
                        "{spelling}: the run ended before it connected"
                    );
                    ensure!(
                        std::time::Instant::now() < deadline,
                        "{spelling}: the run did not connect within 600 s"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => return Err(error.into()),
            }
        };
        let holder = membership_lock_holder();
        drop(connection);
        drop(listener);
        run.join()
            .map_err(|_| anyhow::anyhow!("{spelling}: the run panicked"))??;
        assert_eq!(
            holder,
            Some(runner),
            "{spelling}: the run went ahead without the membership lock"
        );
    }
    Ok(())
}
