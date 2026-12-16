---
type: rules
title: Probe tree rules
---

# Probe tree rules

- Follow the ingest skill and the record schemas.
- Link records from the index and retain existing source citations.
- Use the stored source text for quotes. At a shell, `ctx sweep` lists the tree's findings and `ctx cite verify <paths>` checks quotes; the ctx server refuses a write that adds a structural finding or a broken quote, and, when started with `--cite-audit-hour <0-23>`, audits every quote each night.

[[index]] links the records in this tree.
