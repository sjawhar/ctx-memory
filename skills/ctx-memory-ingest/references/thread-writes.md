# Thread batch writes

Read each new quote's pointer with `ctx_resolve` to verify it before writing. Write
the thread's records in one `ctx_record_put` batch. Put the parent/index page that links
each new record in that same batch, never in a later call: read the page with
`ctx_record_show` and add the link. Updating that parent/index is an
allowed exception to the thread-citation boundary. Include each last-read
`expect_sha256`; a new path uses `"absent"`. On `stale_record`, read again, reconcile
newer text and retry at most three times. If still stale, leave the thread out of `done`.

A refused write changed nothing. For an `orphan` finding, write the same batch again with
`index.md` in it: the text the batch already gave it, or else its whole text from
`ctx_record_show` of `index.md`, with that `data.sha256` as `expect_sha256`, and one line
`- [[<path>]]` added at its end for each path an `orphan` finding names, the full path with
`.md`. In a tree without `index.md`, use the page the rules page links as its root index.
Take nothing out of that page. Updating it is the parent/index exception above. When an
`orphan` finding says `[[<path>]]` is ambiguous (a folder note shares its stem) or does not
reach the record, and asks you to give a record this batch adds another file name, no line
can link it: give that record another file name, change every link to it in the batch, add
the line for its new name instead, and name the new path in your result line. Do this on
whichever refusal says so, the first included. Never rename a record the batch does not
add. When such a finding names no record this batch adds, the record it collides with is
the one this batch adds at the named path less one `.md`: rename that one, or, when the
batch adds none, put back the link the batch took out. Put back that link too for a finding
that asks you to rename nothing and names the page you add the lines to. The thread then
stays in `done`. One case leaves it out: when `ctx_record_show`
refuses that page as too long, the server refuses it for a finding this batch did not
cause, or it is still stale after three reads, link the records from another page that
comes back whole and lands; when no page does, write nothing for those records and leave
the thread out of `done`, as `skill://ctx-memory-ingest/references/long-reads.md` says for
a page refused as too long. Fix any other finding this batch caused and write the batch
again.
