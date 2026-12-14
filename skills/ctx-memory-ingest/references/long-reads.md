# Reads too long to return

A read tool returns ctx's answer whole, or refuses an answer over its limit and returns
nothing of it. A refusal is not absence.

## A thread longer than its answer

Read with `ctx_resolve` every quoted pointer of every listed record, older ones too, and
each `new_pointers` entry the thread answer did not list, at most 50 pointers a call.
Count the distinct older messages individually read this way. Before the result line,
report the numeric unread count: `max(0, omitted_messages - distinct older messages
individually read)`. Do not count an unread or duplicated pointer as read. These reads
are not the whole history; do not drain the omitted history automatically.

## When a read is refused

- A thread: ask again with a smaller `newest`, and count the messages it leaves out as
  unread. Several pointers: ask for fewer in each call. A search: ask again with
  `limit: 100` or a more distinctive word, and say in your report that the search was cut.
  `ctx_open`: add a filter.
- The rules page or the ingest notes: they bind the procedure. Write nothing, name the
  refusal in your report, and end without the result line or the completion line.
- `ctx_pending`: its answer is one page, which ends where its byte budget runs out, so a
  refused `ctx_pending` means one message too long to list even alone. Write nothing,
  name the refusal in your report, and end without the result line. The window waits,
  and the operator's `release` of that message's thread clears it, as below.
- The cycle log: write no entry this round and name its path in your report.
- The page that would link a new record: link the record from another page that
  `ctx_record_show` returns whole, and name the refused page. Another page is a parent page,
  an index, or a related record this thread cites, never one the thread-citation boundary
  forbids you to write. When no such page comes back whole, write nothing for that record
  and give its message no disposition, so the thread stays out of `done` and the runner's
  report names it. Never write a record no page links: the server refuses an orphan.
- A record you must judge or write, or a message you must judge (one message can be too
  long even alone): write nothing to that record, give it no `record-review` line, and
  name it and the refusal in your report. A worker leaves the thread out of `done`. The
  cross step reports the note unapplied and omits it from both arrays. Windows mode names
  that record in no disposition, as for a write it could not land. The runner reports a
  thread that fails twice, and the operator releases it or splits the record. That report
  comes from thread mode. In windows mode a message too long to read even alone leaves its
  window waiting, and the marker does not move. The backlog-age alert is the signal, and
  the operator releases that message's thread with `release <key> <reason>`: `release`
  runs that thread in thread mode and writes a ledger line for each of its new messages,
  so the next windows cycle passes.

Neither a refused cycle log nor a refused note record is a failed required write.
