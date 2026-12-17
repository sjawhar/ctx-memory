//! `ctx db status`: the schema, the graph's state and each sign-in's roles.

use std::collections::BTreeSet;

use anyhow::Result;
use ctx_memory::db::migrate;
use ctx_memory::db::DERIVE_VERSION;

use super::harness::{editing_memberships, names, revision, stderr, succeeded, TestDb, SCHEMA};

#[test]
fn status_lists_each_sign_in_with_the_roles_it_holds() -> Result<()> {
    let Some(mut db) = TestDb::new("status_lists_each_sign_in_with_the_roles_it_holds")? else {
        return Ok(());
    };
    db.migrate()?;
    // The users first, so each is dropped before the group it belongs to.
    let (direct, _) = db.user("direct")?;
    let (through, _) = db.user("through")?;
    let (settable, _) = db.user("settable")?;
    let (admin_only, _) = db.user("adminonly")?;
    let (none, _) = db.user("none")?;
    let group = db.group("group")?;
    // A user that inherits nothing still takes a role's rights with SET ROLE.
    db.admin()?
        .blocking(|client| client.batch_execute(&format!("ALTER ROLE {settable} NOINHERIT")))?;
    succeeded(&db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={direct}"),
        "--grant",
        &format!("ctx_restorer={settable}"),
    ])?)?;
    editing_memberships(|| {
        db.admin()?.blocking(|client| {
            client.batch_execute(&format!(
                "GRANT ctx_fetcher TO {admin_only} WITH ADMIN TRUE, INHERIT FALSE, SET FALSE;
                 GRANT ctx_writer TO {group};
                 GRANT {group} TO {through};"
            ))
        })
    })?;
    let lines = succeeded(&db.ctx(&["db", "status"])?)?;
    let ours: BTreeSet<&str> = lines
        .lines()
        .filter(|line| {
            [&direct, &through, &settable, &admin_only, &none, &group]
                .iter()
                .any(|name| line.contains(name.as_str()))
        })
        .collect();
    let expected = [
        format!("ctx db status: member {direct}: ctx_reader"),
        format!("ctx db status: member {through}: ctx_writer"),
        format!("ctx db status: member {settable}: ctx_restorer"),
    ];
    assert_eq!(
        ours,
        expected.iter().map(String::as_str).collect(),
        "a sign-in holds the roles whose rights reach it, through a group or by SET ROLE; a \
         group, a membership that carries no rights, and a sign-in with no role are not \
         listed:\n{lines}"
    );
    Ok(())
}

#[test]
fn status_of_a_partly_migrated_database_says_so() -> Result<()> {
    let Some(db) = TestDb::new("status_of_a_partly_migrated_database_says_so")? else {
        return Ok(());
    };
    let admin = db.admin()?;
    assert_eq!(migrate::migrate_with(&admin, &[], &[], &[])?, 0);
    let refused = db.ctx(&["db", "status"])?;
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains("holds no ctx schema; ctx db migrate makes it"),
        "{}",
        stderr(&refused)
    );

    let first = migrate::embedded().into_iter().take(1).collect::<Vec<_>>();
    assert_eq!(migrate::migrate_with(&admin, &first, &[], &[])?, 1);
    let refused = db.ctx(&["db", "status"])?;
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        stderr(&refused).contains(
            "holds ctx schema 1; ctx db status reads schema 2 or later, which ctx db migrate makes"
        ),
        "{}",
        stderr(&refused)
    );
    Ok(())
}

#[test]
fn status_prints_each_users_memberships() -> Result<()> {
    let Some(mut db) = TestDb::new("status_prints_each_users_memberships")? else {
        return Ok(());
    };
    let (first, _) = db.user("first")?;
    let (second, _) = db.user("second")?;
    let granted = db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_writer={first}"),
        "--grant",
        &format!("ctx_reader={first}"),
        "--grant",
        &format!("ctx_fetcher={second}"),
    ])?;
    succeeded(&granted)?;
    let lines = succeeded(&db.ctx(&["db", "status"])?)?;
    for expected in [
        format!("ctx db status: member {first}: ctx_reader, ctx_writer"),
        format!("ctx db status: member {second}: ctx_fetcher"),
    ] {
        assert!(
            lines.lines().any(|line| line == expected),
            "no line {expected:?} in:\n{lines}"
        );
    }
    Ok(())
}

#[test]
fn status_prints_the_schema_version() -> Result<()> {
    let Some(db) = TestDb::new("status_prints_the_schema_version")? else {
        return Ok(());
    };
    let before = db.ctx(&["db", "status"])?;
    assert_eq!(before.status.code(), Some(2));
    assert!(
        stderr(&before).contains("holds no ctx schema; ctx db migrate makes it"),
        "{}",
        stderr(&before)
    );

    db.migrate()?;
    assert_eq!(
        succeeded(&db.ctx(&["db", "status"])?)?.lines().next(),
        Some(format!(
            "ctx db status: schema {SCHEMA}, revision none, records 0 (0 below derive version {DERIVE_VERSION}), source records 0, fenced no"
        ).as_str())
    );

    db.seed()?;
    db.admin()?.blocking(|client| {
        client.batch_execute(&format!(
            "{}; UPDATE graph_head SET revision_id = 7;
             UPDATE record SET derive_version = {} WHERE path = 'rules.md';
             UPDATE config_state SET fenced_by = 'cutover';
             INSERT INTO source_record (pointer, version, scheme, source, stream, thread_key, ts,
                                        fetched_at, last_seen, json, window_id)
               VALUES ('echo:1', 'v1', 'echo', 'echo', 'main', 'echo:1', now(), now(), now(), '{{}}', 'w1')",
            revision(7, "write"),
            DERIVE_VERSION - 1
        ))
    })?;
    assert_eq!(
        succeeded(&db.ctx(&["db", "status"])?)?.lines().next(),
        Some(format!(
            "ctx db status: schema {SCHEMA}, revision 7, records 3 (1 below derive version {DERIVE_VERSION}), source records 1, fenced cutover"
        ).as_str())
    );
    Ok(())
}

/// A superuser holds every right without any membership, so status lists none, whatever
/// it was granted.
#[test]
fn status_never_lists_a_superuser() -> Result<()> {
    let Some(mut db) = TestDb::new("status_never_lists_a_superuser")? else {
        return Ok(());
    };
    db.migrate()?;
    let (superuser, _) = db.user("super")?;
    succeeded(&db.ctx(&[
        "db",
        "migrate",
        "--grant",
        &format!("ctx_reader={superuser}"),
    ])?)?;
    let admin = db.admin()?;
    admin.blocking(|client| client.batch_execute(&format!("ALTER ROLE {superuser} SUPERUSER")))?;
    let lines = succeeded(&db.ctx(&["db", "status"])?)?;
    let listed: Vec<String> = lines
        .lines()
        .filter_map(|line| line.strip_prefix("ctx db status: member "))
        .filter_map(|line| line.split_once(": ").map(|(user, _)| user.to_owned()))
        .collect();
    // Control: the server holds superusers that hold every group role's rights, so a listing
    // that let them through would show one.
    let superusers = names(
        &admin,
        "SELECT rolname::text FROM pg_roles WHERE rolsuper AND rolcanlogin",
        &[],
    )?;
    assert!(
        superusers.contains(&superuser),
        "the test's superuser is not one: {superusers:?}"
    );
    let listed_superusers = names(
        &admin,
        "SELECT rolname::text FROM pg_roles WHERE rolname = ANY($1) AND rolsuper",
        &[&listed],
    )?;
    assert!(
        listed_superusers.is_empty(),
        "status lists superusers {listed_superusers:?}:\n{lines}"
    );
    Ok(())
}
