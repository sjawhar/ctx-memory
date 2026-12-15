# Metric series

A metric record holds one value of the series `name` as of `as_of`. Before writing or
judging one, find the series' other records with `ctx_search` with `query` `<name>` and
`limit: 0`; a too-long refusal says what to ask instead.

For each older `as_of` of the same `name`, set `status: superseded` and
`superseded_by: <the newest record's path, with .md>`. Add the newer value's quote and pointer
to `quotes`. Keep the older value and its citations. Only the newest value is `current`.

Write the body under step 5's Close or update text rule in
`skill://ctx-memory-ingest/references/threads.md`: the newer value's quote and at most one
sentence that says what it says, with no link between sources.

A later correction of a value for the same date, or of what that value measures, also
supersedes the old record in this way. Follow the thread-citation boundary for records
that do not cite the assigned thread.
