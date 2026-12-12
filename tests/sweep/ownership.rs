//! Starter-schema ownership of open items.

use anyhow::Result;

use super::starter_schema_violations;

#[test]
fn starter_ownership_is_required_only_while_items_are_open() -> Result<()> {
    for (kind, fields, states) in [
        (
            "decision",
            "statement: Keep the cadence\nrevisit_by: 2999-01-01\n",
            vec!["open", "deferred", "decided", "superseded", "closed"],
        ),
        (
            "commitment",
            "what: Keep the cadence\ndue: 2999-01-01\n",
            vec!["open", "deferred", "completed", "superseded", "closed"],
        ),
        (
            "question",
            "question: Who keeps the cadence?\nrevisit_by: 2999-01-01\n",
            vec![
                "open",
                "deferred",
                "answered",
                "closed",
                "not_found",
                "superseded",
            ],
        ),
    ] {
        for state in states {
            for (owner, allowed_open) in [
                ("owner: Ada Lovelace\n", true),
                ("", false),
                ("owner: unassigned\n", false),
                (
                    "owner: unassigned\nowner_note: Awaiting a named owner\n",
                    true,
                ),
            ] {
                let record=format!("---\ntype: {kind}\nstatus: {state}\n{fields}{owner}tier: 3\nquote: cadence planning summary\nsource: planning summary\n---\n# Cadence\n");
                let violations = starter_schema_violations("starter-ownership-matrix", &record)?;
                let allowed = allowed_open || !matches!(state, "open" | "deferred" | "proposed");
                assert_eq!(
                    violations.is_empty(),
                    allowed,
                    "kind={kind} state={state} owner={owner:?}: {violations:?}"
                );
            }
        }
    }
    Ok(())
}
