//! Refusals when an existing role can exceed the migration's intended authority.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use ctx_memory::db::migrate;

use super::super::harness::{
    allowed, editing_memberships, memberships, stderr, stdout, succeeded, TestDb, SCHEMA,
};

#[test]
fn a_preexisting_group_role_with_cluster_powers_is_refused() -> Result<()> {
    let Some(db) = TestDb::new("a_preexisting_group_role_with_cluster_powers_is_refused")? else {
        return Ok(());
    };
    let installed = TestDb::new("install_group_roles")?.context("test server disappeared")?;
    installed.migrate()?;

    let migrations = migrate::embedded();
    let (roles, schema) = migrations.split_last().context("missing roles migration")?;
    let admin = db.admin()?;
    migrate::migrate_with(&admin, schema, &[], &[])?;
    editing_memberships(|| {
        admin.blocking(|client| {
            for (change, reason) in [
                ("ALTER ROLE ctx_syncer SUPERUSER", "has cluster privileges"),
                ("ALTER ROLE ctx_syncer BYPASSRLS", "has cluster privileges"),
                ("ALTER ROLE ctx_syncer CREATEROLE", "has cluster privileges"),
                ("ALTER ROLE ctx_syncer CREATEDB", "has cluster privileges"),
                (
                    "ALTER ROLE ctx_syncer REPLICATION",
                    "has cluster privileges",
                ),
                (
                    "GRANT pg_read_all_data TO ctx_syncer",
                    "belongs to another role",
                ),
            ] {
                // Cluster roles are shared by the other tests. Never commit these changes.
                let mut transaction = client.transaction()?;
                transaction.batch_execute(change)?;
                let error = transaction
                    .batch_execute(&roles.sql)
                    .err()
                    .with_context(|| format!("the roles migration accepted {change}"))?;
                assert!(
                    format!("{error:#}").contains(&format!("ctx_syncer {reason}")),
                    "{error:#}"
                );
            }
            Ok(())
        })
    })?;
    // The same role with its original attributes can still be used.
    assert_eq!(migrate::migrate(&admin, &[], &[])?, SCHEMA);
    Ok(())
}

#[test]
fn a_grant_to_a_login_role_with_members_is_refused() -> Result<()> {
    let Some(mut db) = TestDb::new("a_grant_to_a_login_role_with_members_is_refused")? else {
        return Ok(());
    };
    db.migrate()?;
    let (login, _) = db.user("login_group")?;
    let (member, _) = db.user("login_member")?;
    let admin = db.admin()?;
    allowed(&admin, &format!("GRANT {login} TO {member}"))?;
    let grant = format!("ctx_reader={login}");
    let refused = db.ctx(&["db", "migrate", "--grant", &grant])?;
    assert_eq!(refused.status.code(), Some(2), "{}", stdout(&refused));
    assert!(
        stderr(&refused).contains(&format!("{login} has members")),
        "{}",
        stderr(&refused)
    );
    assert!(memberships(&admin, &login)?.is_empty());

    allowed(&admin, &format!("REVOKE {login} FROM {member}"))?;
    succeeded(&db.ctx(&["db", "migrate", "--grant", &grant])?)?;
    assert_eq!(
        memberships(&admin, &login)?,
        BTreeSet::from(["ctx_reader".to_owned()])
    );
    Ok(())
}
