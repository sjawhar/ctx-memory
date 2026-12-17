//! The SQL lexer and the check that no migration names an account or gives a right to anything
//! but the six group roles.

use anyhow::{ensure, Context as _, Result};
use ctx_memory::db::migrate;
use ctx_memory::db::{Db, ROLES};
use regex::Regex;

use super::harness::{names, TestDb};

/// One migration's text as Postgres reads it: its code with comments taken out and each string
/// literal and quoted identifier replaced by an empty one, and what was taken out of it.
#[derive(Default)]
struct Lexed {
    code: String,
    literals: Vec<String>,
    identifiers: Vec<String>,
}

fn lex(sql: &str) -> Lexed {
    let mut lexed = Lexed::default();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                lexed.code.push('\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let (mut depth, mut previous) = (1, ' ');
                for c in chars.by_ref() {
                    match (previous, c) {
                        ('/', '*') => (depth, previous) = (depth + 1, ' '),
                        ('*', '/') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            previous = ' ';
                        }
                        _ => previous = c,
                    }
                }
                lexed.code.push(' ');
            }
            '\'' | '"' => {
                let mut text = String::new();
                while let Some(next) = chars.next() {
                    if next != c {
                        text.push(next);
                    } else if chars.peek() == Some(&c) {
                        chars.next();
                        text.push(c);
                    } else {
                        break;
                    }
                }
                if c == '\'' {
                    lexed.literals.push(text);
                    lexed.code.push_str("''");
                } else {
                    lexed.identifiers.push(text);
                    lexed.code.push_str("\"\"");
                }
            }
            // A dollar quote's body is the code of a DO block here, so it is read as code.
            '$' => {
                while chars
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || *next == '_')
                {
                    chars.next();
                }
                if chars.peek() == Some(&'$') {
                    chars.next();
                }
                lexed.code.push(' ');
            }
            _ => lexed.code.push(c),
        }
    }
    lexed
}

/// The string literals a migration may hold beside the six roles' names: record origins,
/// revision kinds, the JSON key the author index reads and the search configuration's name.
const LITERALS: [&str; 9] = [
    "server",
    "reviewed",
    "entities",
    "write",
    "replay",
    "load",
    "config",
    "author_id",
    "public.ctx_simple",
];

/// What in one migration's text could name an account, or gives a right to anything but the
/// six group roles.
///
/// In the whole text, comments too: an address (`@`), a service account (`.iam.`,
/// `gserviceaccount`) and a word shaped like a cloud project id (6 to 30 lowercase letters,
/// digits and hyphens, a hyphen among them; one with no hyphen looks like any SQL word, and in
/// code the next two rules catch it). In code alone: any quoted identifier, since an account
/// name needs quotes for its `@`, `.` and `-`; and any string literal but [`LITERALS`] and the
/// six roles' names. Then what the code does with roles: it makes or changes only the six, as
/// roles that sign in to nothing, with no password and no owner; it grants rights and
/// memberships to the six alone, and memberships of the six alone; and a policy for every role
/// may only read.
fn account_findings(name: &str, sql: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let lower = sql.to_lowercase();
    for needle in ["@", ".iam.", "gserviceaccount"] {
        if lower.contains(needle) {
            found.push(format!("{name} holds {needle:?}"));
        }
    }
    for word in Regex::new(r"\b[a-z][a-z0-9]*(?:-[a-z0-9]+)+\b")?.find_iter(sql) {
        if (6..=30).contains(&word.as_str().len()) {
            found.push(format!(
                "{name} holds a word shaped like a project id: {}",
                word.as_str()
            ));
        }
    }

    let lexed = lex(sql);
    for identifier in &lexed.identifiers {
        found.push(format!("{name} quotes the identifier {identifier:?}"));
    }
    for literal in &lexed.literals {
        if !(LITERALS.contains(&literal.as_str()) || ROLES.contains(&literal.as_str())) {
            found.push(format!("{name} holds the string literal {literal:?}"));
        }
    }
    let code = &lexed.code;
    for role in
        Regex::new(r"(?i)\b(CREATE|ALTER)\s+(ROLE|USER|GROUP)\s+(\w+)([^;]*)")?.captures_iter(code)
    {
        let part = |index| role.get(index).map_or("", |m| m.as_str());
        let (verb, kind, role_name) = (part(1).to_uppercase(), part(2).to_uppercase(), part(3));
        if kind != "ROLE" {
            found.push(format!("{name} makes or changes a {kind}: {role_name}"));
        }
        if !ROLES.contains(&role_name) {
            found.push(format!("{name} makes or changes the role {role_name}"));
        }
        if verb == "CREATE" && !part(4).to_uppercase().contains("NOLOGIN") {
            found.push(format!("{name} does not hold {role_name} to NOLOGIN"));
        }
    }
    for login in Regex::new(r"(?i)\b(NO)?LOGIN\b")?.captures_iter(code) {
        if login.get(1).is_none() {
            found.push(format!("{name} lets a role sign in"));
        }
    }
    if Regex::new(r"(?i)\bPASSWORD\b")?.is_match(code) {
        found.push(format!("{name} sets a password"));
    }
    if Regex::new(r"(?i)\bOWNER\s+TO\b")?.is_match(code) {
        found.push(format!("{name} gives an object to an owner"));
    }
    let audience = Regex::new(r"(?is)\bTO\s+(.*?)\s*(?:\bWITH\b|\bGRANTED\b|\bUSING\b|$)")?;
    let command = Regex::new(r"(?i)\bFOR\s+(\w+)")?;
    let on = Regex::new(r"(?i)\bON\b")?;
    for statement in code.split(';') {
        let statement = statement.trim();
        let upper = statement.to_uppercase();
        let to: Vec<&str> = audience
            .captures(statement)
            .and_then(|captures| captures.get(1))
            .map(|list| list.as_str().split(',').map(str::trim).collect())
            .unwrap_or_default();
        if upper.starts_with("GRANT") {
            for grantee in &to {
                if !ROLES.contains(grantee) {
                    found.push(format!("{name} grants to {grantee}"));
                }
            }
            // What comes between GRANT and TO: rights on an object, or roles to belong to.
            let granted = upper
                .find(" TO ")
                .and_then(|end| statement.get(5..end))
                .unwrap_or_default();
            if !on.is_match(granted) {
                for role in granted.split(',').map(str::trim) {
                    if !ROLES.contains(&role) {
                        found.push(format!("{name} grants the role {role}"));
                    }
                }
            }
        }
        if upper.starts_with("CREATE POLICY") {
            let command = command
                .captures(statement)
                .and_then(|captures| captures.get(1))
                .map_or_else(|| "ALL".to_owned(), |m| m.as_str().to_uppercase());
            let to = if to.is_empty() { vec!["PUBLIC"] } else { to };
            for role in to {
                if role.eq_ignore_ascii_case("PUBLIC") {
                    if command != "SELECT" {
                        found.push(format!("{name} gives every role a policy for {command}"));
                    }
                } else if !ROLES.contains(&role) {
                    found.push(format!("{name} gives the policy to {role}"));
                }
            }
        }
    }
    Ok(found)
}

#[test]
fn the_migrations_name_no_account() -> Result<()> {
    let migrations = migrate::embedded();
    for migration in &migrations {
        let found = account_findings(&migration.name, &migration.sql)?;
        assert!(found.is_empty(), "{found:#?}");
    }
    // Controls: each rule finds the line planted for it in the real roles migration.
    let roles = &migrations
        .iter()
        .find(|migration| migration.name == "0004_roles.sql")
        .context("no roles migration")?
        .sql;
    for (planted, expected) in [
        (
            "GRANT ctx_reader TO \"someone\";",
            "quotes the identifier \"someone\"",
        ),
        (
            "INSERT INTO config_state (git_commit) VALUES ('stray');",
            "holds the string literal \"stray\"",
        ),
        ("-- the owner is someone@example.com", "holds \"@\""),
        ("-- a .iam. address", "holds \".iam.\""),
        ("-- a gserviceaccount", "holds \"gserviceaccount\""),
        (
            "-- see example-project-123",
            "shaped like a project id: example-project-123",
        ),
        (
            "CREATE USER ctx_reader;",
            "makes or changes a USER: ctx_reader",
        ),
        (
            "CREATE ROLE ctx_admin NOLOGIN;",
            "makes or changes the role ctx_admin",
        ),
        (
            "CREATE ROLE ctx_reader;",
            "does not hold ctx_reader to NOLOGIN",
        ),
        ("ALTER ROLE ctx_writer LOGIN;", "lets a role sign in"),
        ("ALTER ROLE ctx_reader PASSWORD NULL;", "sets a password"),
        (
            "ALTER TABLE record OWNER TO ctx_reader;",
            "gives an object to an owner",
        ),
        ("GRANT SELECT ON record TO PUBLIC;", "grants to PUBLIC"),
        (
            "GRANT ctx_reader TO ctx_server_account;",
            "grants to ctx_server_account",
        ),
        (
            "GRANT pg_monitor TO ctx_reader;",
            "grants the role pg_monitor",
        ),
        (
            "CREATE POLICY every ON record FOR INSERT WITH CHECK (true);",
            "gives every role a policy for INSERT",
        ),
        (
            "CREATE POLICY other ON record FOR SELECT TO pg_monitor USING (true);",
            "gives the policy to pg_monitor",
        ),
    ] {
        let found = account_findings("0004_roles.sql", &format!("{roles}\n{planted}\n"))?;
        assert!(
            found.iter().any(|finding| finding.contains(expected)),
            "{planted}: {found:#?}"
        );
    }

    let Some(db) = TestDb::new("the_migrations_name_no_account")? else {
        return Ok(());
    };
    db.migrate()?;
    the_database_gives_rights_to_the_six_alone(&db.admin()?)
}

/// What the migrations made, read from the database: no role but the six, each of them
/// signing in to nothing and belonging to nothing, rights granted to the six alone, and a
/// policy for every role that only reads.
fn the_database_gives_rights_to_the_six_alone(admin: &Db) -> Result<()> {
    // Roles belong to the whole server: leave out its own, its administrator and the users the
    // tests make.
    let made = names(
        admin,
        "SELECT rolname::text FROM pg_roles
          WHERE rolname !~ '^pg_' AND rolname <> current_user AND rolname !~ '^ctx_test_'",
        &[],
    )?;
    assert_eq!(
        made,
        ROLES.iter().map(|role| (*role).to_owned()).collect(),
        "the server holds a role the migrations made besides the six"
    );
    let signs_in = names(
        admin,
        "SELECT rolname::text FROM pg_roles WHERE rolname = ANY($1) AND rolcanlogin",
        &[&ROLES.as_slice()],
    )?;
    assert!(signs_in.is_empty(), "a group role signs in: {signs_in:?}");
    let belongs = names(
        admin,
        "SELECT u.rolname::text FROM pg_auth_members m JOIN pg_roles u ON u.oid = m.member
          WHERE u.rolname = ANY($1)",
        &[&ROLES.as_slice()],
    )?;
    assert!(
        belongs.is_empty(),
        "a group role belongs to another role: {belongs:?}"
    );

    let grantees = names(
        admin,
        "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END
           FROM pg_class c, aclexplode(c.relacl) a
          WHERE c.relnamespace = 'public'::regnamespace AND a.grantee <> c.relowner
         UNION
         SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END
           FROM pg_attribute t JOIN pg_class c ON c.oid = t.attrelid, aclexplode(t.attacl) a
          WHERE c.relnamespace = 'public'::regnamespace AND a.grantee <> c.relowner",
        &[],
    )?;
    ensure!(
        !grantees.is_empty(),
        "UNKNOWN: the database lists no grant at all"
    );
    for grantee in &grantees {
        assert!(
            ROLES.contains(&grantee.as_str()),
            "the migrations grant to {grantee}: {grantees:?}"
        );
    }
    let policies: Vec<(String, String)> = admin.blocking(|client| {
        client
            .query(
                "SELECT unnest(roles)::text, cmd FROM pg_policies WHERE schemaname = 'public'",
                &[],
            )?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    })?;
    ensure!(
        !policies.is_empty(),
        "UNKNOWN: the database lists no policy at all"
    );
    for (role, command) in &policies {
        assert!(
            ROLES.contains(&role.as_str()) || (role == "public" && command == "SELECT"),
            "a policy for {command} goes to {role}: {policies:?}"
        );
    }
    Ok(())
}
