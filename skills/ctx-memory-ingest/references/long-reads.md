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

## A cut message line

A `grep` of `records.jsonl` shows each matching line whole up to about 46 KB. A longer one comes
back as a window around its match, with `Some lines truncated to`: read that message whole with
`ctx_resolve` using its pointer. The lines grep shows around a match keep at most 512 bytes and
end in `...`; grep for such a message itself, or read it with `ctx_resolve`. A grep result also
stops at 50 KB: a last line `[Showing lines 1-N of M (… limit)…]` means the matches past it were
left out whole. Grep again with a narrower pattern for the messages you need.

When a `read` of a `records.jsonl` line shows a cut notice (`(partial, …)` or
`[Line … exceeds … limit]`), read that message whole with `ctx_resolve` using its pointer.

If `ctx_resolve` refuses a message as too long, follow the message case below: write nothing
for the message, give it no disposition, and leave its window waiting.

## When a read is refused

Each read tool's refusal says what to do next. These are its words:

- `ctx_resolve` of a thread: "Ask again with fewer pointers, or a smaller newest, and count the
  messages left out as unread."
- `ctx_resolve` of pointers: "Resolve fewer pointers in one call."
- `ctx_search`: "Ask again with limit 100, or with a more distinctive word, and say in your
  report that the search was cut."
- `ctx_open`: "Ask again with an owner or waiting_on filter, or with overdue: true, and say in
  your report that the list was cut."
- `ctx_dossier`: "Name the entity more narrowly."
- `ctx_pending`: "Ask again with limit 1. If that is refused too, the window's next message is
  too long to list even alone: write nothing, name this in your report, and end without the
  result line." The window waits, and the operator's `release` of that message's thread
  clears it, as below.
- `ctx_rules`: "The rules page and schemas are too long to read: write nothing, name this in
  your report, and end without the result or completion line." The ingest notes bind the
  procedure too: when `ctx_record_show` refuses them, do the same.
- `ctx_record_show`: "This record cannot be read whole here: write nothing to it, and name it
  in your report as too long to read."

What a refused record or message means in each case:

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
