# Metric series

A metric record holds one value of the series `name` as of `as_of`. Before writing or
judging one, find the series' other records with `ctx search "<name>" --limit 0`.

For each older `as_of` of the same `name`, set `status: superseded` and
`superseded_by: <the newest record's path, with .md>`. Add the newer value's quote and pointer
to `quotes`. Keep the older value and its citations. Only the newest value is `current`.

A later correction of a value for the same date, or of what that value measures, also
supersedes the old record in this way. Follow the thread-citation boundary for records
that do not cite the assigned thread.
