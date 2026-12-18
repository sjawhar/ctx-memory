# Reads too long to return

A read tool returns ctx's answer whole, or refuses an answer over its limit and returns
nothing of it. A refusal is not absence. `ctx_resolve` of one pointer without `thread` is
the exception: it returns an answer over its limit in parts.

## A thread longer than its answer

Read with `ctx_resolve` every quoted pointer of every listed record, older ones too, and
each `new_pointers` entry the thread answer did not list, at most 50 pointers a call.
Count the distinct older messages individually read this way. Before the result line,
report the numeric unread count: `max(0, omitted_messages - distinct older messages
individually read)`. Do not count an unread or duplicated pointer as read. These reads
are not the whole history; do not drain the omitted history automatically.

## A message read in parts

`ctx_resolve` of one pointer without `thread` returns an answer over its limit in parts.
Each part is JSON: `{"pointer", "sha256", "part", "parts", "minutes_left", "stop_at_minutes",
"text"}`. The call returns part 1; ask for each other part with the same one pointer,
`part: <k>` and that `sha256`. The
`text` of parts 1 to `parts`, joined in that order, is ctx's whole JSON answer for the
message. Read every part before you judge the message. Then write its records and give it
its disposition, as for any other message.

Work a window's other messages first: write their records and settle their dispositions.
Then read a long message's parts, so a long read cannot leave the rest of the window undone.
Read every part, however many there are: no count of parts is too many to read. A message
whose parts you cannot all read in this session stays waiting: give it no disposition and
name it in your report, as the message case below says.

`minutes_left` is how many minutes are left before your time limit stops this session,
read as the part is returned. `stop_at_minutes` is how many a session of your kind needs
after its last read to write its records and finish. A session stopped at its limit ends
without its result line: a thread worker's dispositions are then none of them recorded, those
of the other messages too, and a windows-mode session keeps only the `window-result` lines it
wrote before the limit (`windows.md`, step 10). Whenever a part, one you read again included,
says `minutes_left` under `stop_at_minutes`, stop work on that message: give it no disposition
unless you have read every part of one answer (one sha256) and written all its records, name it
in your report, and end with your result line. Parts of two answers do not make one: parts 1
and 2 of one sha256 and part 3 of another leave the message unread. When `minutes_left` is
null, no end time was given; read on.

The tool checks the clock too: a part you ask for, part 1, a later part or one you read
again, when fewer minutes are left than `stop_at_minutes`, is refused with "<m> minutes
left, under this session's <s>: stop reading this message's parts, give it no disposition
unless you have read every part of one answer (one sha256) and written all its records,
name it in your report, and end with your result line." Do what it says. Work on the other
messages can take long enough that part 1 had time to spare and a later part does not.

One complete read serves the message wherever you need it. When several waiting windows
list it, give it its disposition in every one of them, and do not read it again for each:
a second read fills your context with the same parts and may return a newer version.

A long session can drop older tool results from its context. As you read each part, note
its `sha256` and `parts` with what it holds that you may use: the people, the decisions,
the dates and the words you may quote, so a part you read again comes from the same
version. Before you quote from a part, or check a quote against the message, read that part
again with the same pointer, `part` and that `sha256`: the tool returns it from the answer
it kept, without reading the message again. Check a quote against the parts of that one
answer, never by resolving the message again.

A part asked for with a `sha256` the tool no longer keeps is refused: you read the
message again since then, or read four other messages in parts since, and the tool keeps
only the newest answers. Read it again from part 1, without `part` or `sha256`, and read
every part of that answer. If you still cannot read every part of one answer, follow the
message case below.

## A cut message line

When a `read` or `grep` of a `records.jsonl` line shows a cut notice (`(partial, …)`,
`Some lines truncated to`, or `[Line … exceeds … limit]`), read that message whole
with `ctx_resolve` using its pointer. An answer too long to return whole comes back in
parts: read every part, as "A message read in parts" says, then judge the message and
give it its disposition.

## When a read is refused

Each read tool's refusal says what to do next. These are its words:

- `ctx_resolve` of a thread: "Ask again with fewer pointers, or a smaller newest, and count the
  messages left out as unread. If newest 1 is refused too, read the messages you need each by
  its own pointer, without thread: an answer to one pointer comes back in parts."
- `ctx_resolve` of pointers: "Resolve fewer pointers in one call: an answer to one pointer comes
  back in parts."
- `ctx_search`: "Ask again with limit 100, or with a more distinctive word, and say in your
  report that the search was cut."
- `ctx_open`: "Ask again with an owner or waiting_on filter, or with overdue: true, and say in
  your report that the list was cut."
- `ctx_dossier`: "Name the entity more narrowly, or ask with named: true for only the records
  with that name."
- `ctx_pending`: "Ask again with limit 1. If that is refused too, the window's next message is
  too long to list even alone: write nothing, name this in your report, and end without the
  result line." The window waits, and the operator's `release` of that message's thread
  clears it, as below.
- `ctx_rules`: "The rules page and schemas are too long to read: write nothing, name this in
  your report, and end without the result or completion line." The ingest notes bind the
  procedure too: when `ctx_record_show` refuses them, do the same.
- `ctx_record_show`: "This record cannot be read whole here: write nothing to it, and name it
  in your report as too long to read."

What a refused record, or a message you could not read every part of, means in each case:

- The cycle log: write no entry this round and name its path in your report.
- The page that would link a new record: link the record from another page that
  `ctx_record_show` returns whole, and name the refused page. Another page is a parent page,
  an index, or a related record this thread cites, never one the thread-citation boundary
  forbids you to write. When no such page comes back whole, write nothing for that record
  and give its message no disposition, so the thread stays out of `done` and the runner's
  report names it. Never write a record no page links: the server refuses an orphan.
- A record you must judge or write: write nothing to that record, give it no
  `record-review` line, and name it and the refusal in your report. A worker leaves the
  thread out of `done`. The cross step reports the note unapplied and omits it from both
  arrays. Windows mode names that record in no disposition, as for a write it could not
  land. The runner reports a thread that fails twice, and the operator releases it or
  splits the record. That report comes from thread mode.
- A message whose parts you could not all read: write nothing for it, give it no
  disposition, and name it in your report. A worker leaves the thread out of `done`. In
  windows mode its window waits, and the marker does not move. The backlog-age alert is the
  signal, and the operator releases that message's thread with `release <key> <reason>`:
  `release` runs that thread in thread mode and writes a ledger line for each of its new
  messages, so the next windows cycle passes.

Neither a refused cycle log nor a refused note record is a failed required write.
