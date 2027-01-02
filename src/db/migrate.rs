//! `ctx db migrate`: the numbered migrations of `migrations/`, each applied once in its own
//! transaction and never edited after, then the memberships a deployment grants and revokes.
//!
//! `schema_migration` records each applied migration with the SHA-256 of its text, and a
//! migration whose recorded text differs from this release's is refused before anything is
//! applied: a change to the schema is a new migration.

use std::io::Write;

use anyhow::{bail, ensure, Context as _, Result};
use serde::Serialize;

use super::{Db, ROLES};

/// One migration: its number, its file name and its SQL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    pub name: String,
    pub sql: String,
}

const EMBEDDED: [(u32, &str, &str); 4] = [
    (
        1,
        "0001_graph.sql",
        include_str!("../../migrations/0001_graph.sql"),
    ),
    (
        2,
        "0002_sources.sql",
        include_str!("../../migrations/0002_sources.sql"),
    ),
    (
        3,
        "0003_search.sql",
        include_str!("../../migrations/0003_search.sql"),
    ),
    (
        4,
        "0004_roles.sql",
        include_str!("../../migrations/0004_roles.sql"),
    ),
];

const LEDGER: &str = "CREATE TABLE IF NOT EXISTS schema_migration (
  version     int PRIMARY KEY,
  sha256      text NOT NULL,
  applied_at  timestamptz NOT NULL DEFAULT now()
)";

/// The key of the advisory lock every `ctx db migrate` of one database takes, so two never
/// apply a migration or edit memberships at once.
pub const LOCK_KEY: i64 = 7_233_901_486_151_236_897;

/// Takes the migration lock for the rest of `transaction`, which reads at READ COMMITTED: each
/// check after the lock must see what the run that held it before committed, even where the
/// session's default is REPEATABLE READ or SERIALIZABLE.
fn lock(transaction: &mut super::Transaction<'_>) -> Result<()> {
    transaction.batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY])?;
    Ok(())
}

/// This release's migrations.
#[must_use]
pub fn embedded() -> Vec<Migration> {
    EMBEDDED
        .iter()
        .map(|(version, name, sql)| Migration {
            version: *version,
            name: (*name).to_owned(),
            sql: (*sql).to_owned(),
        })
        .collect()
}

/// Reads `ROLE=USER` as the `(role, user)` pair [`migrate`] takes, refusing a role that is not
/// one of [`ROLES`].
///
/// # Errors
///
/// Returns the reason when the value has no `=`, names an invalid user, or names another role.
pub fn parse_membership(value: &str) -> std::result::Result<(String, String), String> {
    let (role, user) = value
        .split_once('=')
        .ok_or_else(|| format!("{value} is not ROLE=USER"))?;
    known_role(role)?;
    valid_user(user)?;
    Ok((role.to_owned(), user.to_owned()))
}

fn known_role(role: &str) -> std::result::Result<(), String> {
    if ROLES.contains(&role) {
        Ok(())
    } else {
        Err(format!(
            "{role} is not one of the roles ctx db migrate grants: {}",
            ROLES.join(", ")
        ))
    }
}

/// PostgreSQL's quoted identifiers still truncate at 63 bytes; refuse a name that could
/// otherwise grant privileges to a different account. A group role is no user: a member of it
/// would gain the role it was given.
fn valid_user(user: &str) -> std::result::Result<(), String> {
    if user.is_empty() || user.len() > 63 || user.contains('\0') {
        Err("a database user name must be 1 to 63 bytes and contain no NUL".to_owned())
    } else if ROLES.contains(&user) {
        Err(format!(
            "{user} is a group role, not a user; a group role belongs to no other"
        ))
    } else {
        Ok(())
    }
}

/// Applies this release's migrations the database lacks, then the grants and the revokes.
/// Returns the schema version: the newest migration applied.
///
/// The first migration that alters a live table must set a local `lock_timeout` before the
/// alteration, so a busy table cannot leave the migration waiting indefinitely.
///
/// # Errors
///
/// Returns an error when a role is not one of [`ROLES`], a user name is invalid, an applied
/// migration's text changed, a migration fails, or a grant or revoke fails.
pub fn migrate(db: &Db, grants: &[(String, String)], revokes: &[(String, String)]) -> Result<u32> {
    migrate_with(db, &embedded(), grants, revokes)
}

/// [`migrate`] with the migrations given.
///
/// # Errors
///
/// As [`migrate`], and when the versions are not 1, 2, 3 and on, in order.
pub fn migrate_with(
    db: &Db,
    migrations: &[Migration],
    grants: &[(String, String)],
    revokes: &[(String, String)],
) -> Result<u32> {
    for (role, user) in grants.iter().chain(revokes) {
        known_role(role)
            .and_then(|()| valid_user(user))
            .map_err(|reason| anyhow::anyhow!("ctx db migrate: {reason}"))?;
    }
    for (expected, migration) in (1..).zip(migrations) {
        ensure!(
            migration.version == expected,
            "ctx db migrate: migration {} ({}) is out of order; migration {expected} comes next",
            migration.version,
            migration.name
        );
    }
    db.blocking(|client| {
        let mut transaction = client.transaction()?;
        lock(&mut transaction)?;
        transaction.batch_execute(LEDGER)?;
        applied_unchanged(&mut transaction, migrations)?;
        transaction.commit()?;

        for migration in migrations {
            let mut transaction = client.transaction()?;
            lock(&mut transaction)?;
            if applied_unchanged(&mut transaction, std::slice::from_ref(migration))? {
                continue;
            }
            transaction.batch_execute(&migration.sql).with_context(|| {
                format!(
                    "ctx db migrate: applying migration {} ({})",
                    migration.version, migration.name
                )
            })?;
            transaction.execute(
                "INSERT INTO schema_migration (version, sha256) VALUES ($1, $2)",
                &[&version_column(migration.version)?, &sha256(&migration.sql)],
            )?;
            transaction.commit()?;
        }

        let mut transaction = client.transaction()?;
        lock(&mut transaction)?;
        // Each grant and revoke locks its role, which belongs to the whole server; taking the
        // roles in name order keeps runs on two databases from each holding what the other
        // waits for. The sort is stable, so one role's grants still come before its revokes.
        let mut edits: Vec<(&str, &str, bool)> = grants
            .iter()
            .map(|(role, user)| (role.as_str(), user.as_str(), true))
            .chain(
                revokes
                    .iter()
                    .map(|(role, user)| (role.as_str(), user.as_str(), false)),
            )
            .collect();
        edits.sort_by_key(|(role, _, _)| *role);
        for (role, user, grant) in edits {
            if !grant {
                revoke(&mut transaction, role, user)?;
                continue;
            }
            if let Some(account) = transaction.query_opt(
                "SELECT r.rolcanlogin,
                        EXISTS (SELECT FROM pg_auth_members m WHERE m.roleid = r.oid)
                 FROM pg_roles r WHERE r.rolname = $1",
                &[&user],
            )? {
                ensure!(
                    account.try_get::<_, bool>(0)?,
                    "ctx db migrate: {user} signs in to nothing; ctx db migrate grants roles to \
                     users that sign in"
                );
                ensure!(
                    !account.try_get::<_, bool>(1)?,
                    "ctx db migrate: {user} has members; grant the role to each user that needs it"
                );
            }
            transaction
                .batch_execute(&format!("GRANT {role} TO {}", identifier(user)))
                .with_context(|| format!("ctx db migrate: granting {role} to {user}"))?;
        }

        let schema: i32 = transaction
            .query_one(
                "SELECT coalesce(max(version), 0) FROM schema_migration",
                &[],
            )?
            .try_get(0)?;
        let schema = u32::try_from(schema).context("the schema version is negative")?;
        transaction.commit()?;
        Ok(schema)
    })
}

fn applied_unchanged(
    transaction: &mut super::Transaction<'_>,
    migrations: &[Migration],
) -> Result<bool> {
    let mut all_applied = true;
    for migration in migrations {
        let applied = transaction.query_opt(
            "SELECT sha256, applied_at::text FROM schema_migration WHERE version = $1",
            &[&version_column(migration.version)?],
        )?;
        let Some(applied) = applied else {
            all_applied = false;
            continue;
        };
        let (recorded, at): (String, String) = (applied.try_get(0)?, applied.try_get(1)?);
        let now = sha256(&migration.sql);
        if recorded != now {
            bail!(
                "ctx db migrate: migration {} ({}) changed after it was applied at {at}: its \
                 sha256 is {now}, the applied one's {recorded}; a change to the schema is a new \
                 migration",
                migration.version,
                migration.name
            );
        }
    }
    Ok(all_applied)
}

fn revoke(client: &mut super::Transaction<'_>, role: &str, user: &str) -> Result<()> {
    let members = "SELECT g.rolname::text FROM pg_auth_members m
                     JOIN pg_roles r ON r.oid = m.roleid
                     JOIN pg_roles u ON u.oid = m.member
                     JOIN pg_roles g ON g.oid = m.grantor
                    WHERE r.rolname = $1 AND u.rolname = $2";
    let grantors: Vec<String> = client
        .query(members, &[&role, &user])?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<std::result::Result<_, _>>()?;
    for grantor in &grantors {
        client
            .batch_execute(&format!(
                "REVOKE {role} FROM {} GRANTED BY {}",
                identifier(user),
                identifier(grantor)
            ))
            .with_context(|| format!("ctx db migrate: revoking {role} from {user}"))?;
    }
    ensure!(
        client.query(members, &[&role, &user])?.is_empty(),
        "ctx db migrate: {user} still holds {role} after its revoke"
    );
    Ok(())
}

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sha256(text: &str) -> String {
    crate::protocol::sha256_hex(text.as_bytes())
}

fn version_column(version: u32) -> Result<i32> {
    i32::try_from(version)
        .with_context(|| format!("ctx db migrate: migration {version} is above {}", i32::MAX))
}

/// What `ctx db migrate` did. In JSON each membership is an object with its `role` and `user`.
#[derive(Debug, Serialize)]
pub struct Migrated<'a> {
    pub schema: u32,
    #[serde(serialize_with = "memberships")]
    pub granted: &'a [(String, String)],
    #[serde(serialize_with = "memberships")]
    pub revoked: &'a [(String, String)],
}

// serde hands a `serialize_with` function a reference to the field, here itself a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn memberships<S: serde::Serializer>(
    pairs: &&[(String, String)],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Membership<'a> {
        role: &'a str,
        user: &'a str,
    }
    serializer.collect_seq(pairs.iter().map(|(role, user)| Membership { role, user }))
}

/// `ctx db migrate`'s line.
///
/// # Errors
///
/// Returns the writer's error.
pub fn print_migrated(migrated: &Migrated<'_>, out: &mut dyn Write) -> std::io::Result<()> {
    write!(out, "ctx db migrate: schema at {}", migrated.schema)?;
    for (role, user) in migrated.granted {
        write!(out, "; granted {role} to {user}")?;
    }
    for (role, user) in migrated.revoked {
        write!(out, "; revoked {role} from {user}")?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use super::{embedded, parse_membership};
    use anyhow::{Context as _, Result};

    /// Every file of `migrations/` is embedded, numbered by its name, in order, with its text.
    #[test]
    fn every_migration_file_is_embedded_in_order() -> Result<()> {
        let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut files: Vec<(String, String)> = std::fs::read_dir(directory)?
            .map(|entry| {
                let path = entry?.path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("a migration file name is not UTF-8")?
                    .to_owned();
                Ok((name, std::fs::read_to_string(&path)?))
            })
            .collect::<Result<_>>()?;
        files.sort();
        let embedded: Vec<(String, String)> = embedded()
            .into_iter()
            .map(|migration| (migration.name, migration.sql))
            .collect();
        assert_eq!(embedded, files);
        for (expected, migration) in (1..).zip(super::embedded()) {
            assert_eq!(migration.version, expected);
            assert!(
                migration.name.starts_with(&format!("{expected:04}_")),
                "{}",
                migration.name
            );
        }
        Ok(())
    }

    #[test]
    fn a_membership_names_one_of_the_roles_and_a_user() {
        assert_eq!(
            parse_membership("ctx_reader=someone"),
            Ok(("ctx_reader".to_owned(), "someone".to_owned()))
        );
        for refused in ["ctx_reader", "ctx_reader=", "postgres=someone"] {
            assert!(parse_membership(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_membership_cannot_target_a_truncated_or_nul_terminated_name() {
        for user in ["a".repeat(64), "é".repeat(32), "name\0suffix".to_owned()] {
            assert!(
                parse_membership(&format!("ctx_reader={user}")).is_err(),
                "{user:?}"
            );
        }
        for user in ["a".repeat(63), "é".repeat(31), "Mixed \" name".to_owned()] {
            assert!(
                parse_membership(&format!("ctx_reader={user}")).is_ok(),
                "{user:?}"
            );
        }
    }

    /// A group role made a member of another would give every member of the first the rights
    /// of the second.
    #[test]
    fn a_group_role_is_no_user() {
        for role in super::ROLES {
            assert!(
                parse_membership(&format!("ctx_writer={role}")).is_err(),
                "{role}"
            );
        }
    }
}
