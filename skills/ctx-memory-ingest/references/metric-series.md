# Metric series

A metric record holds one value of the series `name` as of `as_of`. Before writing or
judging one, find the series' other records with `ctx_search` with `query` `<name>` and
`limit: 0`; a too-long refusal says what to ask instead.

For each older `as_of` of the same `name`, set `status: superseded` and
`superseded_by: <the newest record's path, with .md>`. Add the newer value's quote and pointer
to `quotes`. Keep the older value and its citations. Only the newest value is `current`.

Write the newer value's quote and at most one sentence that says what it says, with no link
between sources, in the body. Do not add a link between sources, a cause, a purpose, a
remaining gap or a next step that no cited source states.

A later correction of a value for the same date, or of what that value measures, also
supersedes the old record in this way.
