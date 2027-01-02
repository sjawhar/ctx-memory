//! Compare grants independently of row policies and of individual statements' column lists.

use anyhow::{bail, ensure, Result};
use ctx_memory::db::Db;
use std::collections::BTreeSet;

use super::super::harness::{names, TABLES};

// Keep grants at their original scope: a table grant is not a column grant. Include grants
// inherited by the login and grants that apply to every login. Extension-owned objects are not
// part of the schema's grant contract.
const PRIVILEGES: &str = "
WITH objects AS (
    SELECT c.oid, c.relname, c.relacl, c.relkind
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')
      AND NOT EXISTS (SELECT FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                        AND d.objid = c.oid AND d.deptype = 'e')
), grants AS (
    SELECT CASE WHEN o.relkind = 'S' THEN 'sequence ' ELSE '' END || o.relname AS object,
           acl.*
    FROM objects o CROSS JOIN LATERAL aclexplode(o.relacl) acl
    UNION ALL
    SELECT o.relname || '.' || a.attname, acl.*
    FROM objects o JOIN pg_attribute a ON a.attrelid = o.oid
    CROSS JOIN LATERAL aclexplode(a.attacl) acl
    WHERE NOT a.attisdropped
)
SELECT privilege_type || ' ' || object || CASE WHEN is_grantable THEN ' WITH GRANT OPTION' ELSE '' END
FROM grants WHERE CASE WHEN grantee = 0 THEN true ELSE pg_has_role(grantee, 'USAGE') END";

pub(super) fn check(login: &Db, role: &str) -> Result<()> {
    let actual = names(login, PRIVILEGES, &[])?;
    let expected = expected(role)?;
    let extra: Vec<_> = actual.difference(&expected).collect();
    let missing: Vec<_> = expected.difference(&actual).collect();
    ensure!(
        extra.is_empty() && missing.is_empty(),
        "{role}: extra grants {extra:?}; missing grants {missing:?}"
    );
    Ok(())
}

const LIVE_SOURCE_COLUMNS: &[&str] = &[
    "source_record.pointer",
    "source_record.version",
    "source_record.scheme",
    "source_record.source",
    "source_record.stream",
    "source_record.thread",
    "source_record.thread_key",
    "source_record.ts",
    "source_record.fetched_at",
    "source_record.last_seen",
    "source_record.json",
];

const MIRROR_RECORD_COLUMNS: &[&str] = &[
    "record.path",
    "record.raw",
    "record.sha256",
    "record.origin",
    "record.revision_id",
    "record.derive_version",
    "record.frontmatter",
    "record.front_error",
    "record.tier",
    "record.s_title",
    "record.s_quote",
    "record.s_statement",
    "record.s_aliases",
    "record.s_attributes",
    "record.s_body",
];

fn expected(role: &str) -> Result<BTreeSet<String>> {
    let mut grants = BTreeSet::new();
    let mut add = |privileges: &str, objects: &[&str]| {
        for privilege in privileges.split_ascii_whitespace() {
            grants.extend(objects.iter().map(|object| format!("{privilege} {object}")));
        }
    };
    match role {
        "ctx_writer" | "ctx_fetcher" | "ctx_reader" => add("SELECT", &TABLES),
        "ctx_syncer" => {
            for table in TABLES.into_iter().filter(|table| *table != "embedding") {
                add("SELECT", &[table]);
            }
        }
        "ctx_replayer" => add(
            "SELECT",
            &["config_file", "config_state", "mirror_position"],
        ),
        "ctx_restorer" => add(
            "SELECT",
            &["marker", "marker_page", "mirror_position", "config_state"],
        ),
        _ => bail!("no grant contract for {role}"),
    }
    if matches!(role, "ctx_writer" | "ctx_syncer") {
        add("INSERT", &["revision", "revision_file"]);
        add("INSERT UPDATE", &["graph_head"]);
        add("INSERT UPDATE DELETE", &["record_cite"]);
        add("USAGE", &["sequence revision_id_seq"]);
    }
    if matches!(role, "ctx_syncer" | "ctx_replayer") {
        add("INSERT UPDATE DELETE", &["config_file"]);
        add(
            "INSERT",
            &[
                "config_state.one",
                "config_state.git_commit",
                "config_state.blocked",
            ],
        );
        add(
            "UPDATE",
            &["config_state.git_commit", "config_state.blocked"],
        );
        add("INSERT UPDATE", &["mirror_position"]);
    }
    match role {
        "ctx_writer" => {
            add("INSERT UPDATE DELETE", &["record", "link"]);
            add("INSERT UPDATE", &["marker", "marker_page"]);
            add("INSERT", &["marker_event", "embedding"]);
            add("INSERT", LIVE_SOURCE_COLUMNS);
        }
        "ctx_fetcher" => {
            add("INSERT", &["embedding", "fetch_window", "source_record"]);
            add("UPDATE", &["source_record.last_seen"]);
            add("INSERT UPDATE", &["source_declaration"]);
        }
        "ctx_syncer" => {
            add("DELETE", &["record"]);
            add("INSERT UPDATE", MIRROR_RECORD_COLUMNS);
            add(
                "UPDATE",
                &[
                    "record.embed_sha256",
                    "record.embed_model",
                    "link.target_id",
                ],
            );
            add("INSERT DELETE", &["link"]);
        }
        "ctx_restorer" => {
            add(
                "UPDATE",
                &[
                    "sequence revision_id_seq",
                    "marker",
                    "marker_page",
                    "mirror_position",
                    "config_state.restoring",
                ],
            );
        }
        _ => {}
    }
    Ok(grants)
}
