# Per-cycle procedure for windows mode

1. Run `ctx_rules` (the rules page and record schemas). When `data.ingest_notes`
   is set, read that path with `ctx_record_show`. Read `ctx_pending`. Handle a read refused
   as too long by `skill://ctx-memory-ingest/references/long-reads.md`.
2. Handle every window it lists that your prompt names as this cycle's, oldest first; with a
   window cap, give it `limit: <N>`. A window your prompt does not name is a later cycle's: the
   runner keeps no disposition for it. When it lists none, say so and stop. A window with zero
   `new_messages` has nothing to record and nothing to report: the runner passes it. When every
   window this cycle holds is empty, report that it found nothing new. A message your prompt
   names as already having a disposition has one from an earlier session: give it none, and
   work only the window's other messages.
3. Read each window's `dir`: `records.jsonl` (one message per line, with
   its `pointer`, `thread`, `ts`, `author` and `text`), `rendered.md` and `delta.md` (the
   records each new message touches; update, supersede or close those instead of minting).
   Work only from the messages `ctx_pending` lists, and read `records.jsonl` by their
   pointers, a few at a time, never whole. A message is read only when you have read all its
   text: text in `rendered.md` that runs past the page you read, or a cut line in
   `records.jsonl` (`(partial, …)`, `Some lines truncated to`, or `[Line … exceeds … limit]`),
   leaves it unread; read it with `ctx_resolve` using its pointer. An answer too long to return whole
   comes back in parts: work the window's other messages first, then read every part, as
   `long-reads.md` says, before you judge it, and give the message its disposition in every
   window that lists it from that one read.
4. When a window holds a meeting (notes, transcript or calendar event), read
   `skill://ctx-memory-ingest/references/meetings.md` before you write its records.
5. Cite each message by the `pointer` of its line in `records.jsonl`, copied exactly (a
   commit's whole 40-character SHA, for example), or the line's `thread` pointer for a record
   about a whole thread. Do not copy raw messages into the tree.
6. Extract decisions, commitments, questions, metrics and entities, each with its owner,
   `waiting_on`, dates, status, a verbatim quote of at most about 20 words, the source
   pointer and a tier. Before you write the first record, read
   `skill://ctx-memory-ingest/references/record-rules.md`, and before you mint one, check it
   against `skill://ctx-memory-ingest/references/not-a-record.md`. Search for the entity,
   event or open item first (`ctx_search`, `ctx_dossier`, `ctx_open`) and update it when it
   exists. Link every new record from a parent or index.
7. Record the cycle in the cycle log the rules page names in its `cycle_log` field, if any,
   as data only: the window id, the counts, and what was minted, updated and closed, as
   wikilinks. Do not narrate your reasoning. With no cycle log named, write no record about
   the cycle. A cycle log that does not exist yet is a new record: write it in the same call
   as the index page you change to link it.
8. Verify each new quote against its source with `ctx_resolve`, with `thread: true` for a
   thread pointer. Verify a quote from a message you read in parts against the parts of that
   answer, read again by `part` and `sha256` as `long-reads.md` says, not by a new resolve.
9. Write with the `ctx_record_put` tool: its `records` list holds each record's tree path,
   the whole record, frontmatter and body, as `content`, and as `expect_sha256` the
   `data.sha256` that `ctx_record_show` returned for the text you started from, or
   `absent` for a new path, where it finds no record. Every write starts with that read, the
   cycle log entry and the parent or index page a new record is linked from included.
   `ctx_record_rm` may remove only a record this session created, never an existing record
   or source link. Each tool runs `ctx record put` or `ctx record rm` against the server with
   no shell. A refused write fails with its findings and changes nothing: fix them and call
   again. A write that fails with `stale_record` changes nothing either: a record it names
   changed since you read it, so read that record again with
   `ctx_record_show`, make your change to the text it holds now, and write
   again with its new `sha256`. A record whose write you could not land does not hold what
   you meant to write: name it in no disposition of a `window-result` line, so those
   messages' window waits for the next cycle. Write each new record in the same
   `ctx_record_put` call as the parent or index page you change to link it, never in a call
   before that page: the call's `records` list holds both, the new record with `absent` and
   the page's whole text with the `data.sha256` you read, or `absent` when the page is new
   too. New records that link each other go in that call too. To remove a record a page
   links, give `ctx_record_rm` the record's `expect_sha256` and, in `records`, that page's
   whole text without the link and its `data.sha256`: the record and the unlink go in one
   change. To remove more records this session created in that change, list them in
   `deletes: [{"path": "decisions/extra.md", "expect_sha256": "<its data.sha256>"}]`.
   Give `expect_sha256` for the primary record too.
   The server checks every call against the whole tree, commits it all or none, and
   refuses one that adds a structural finding anywhere: a record no page links to, a link
   with no record, or any other. So a cycle that stops between calls leaves neither, and you
   run no check of your own after a write. Write a call refused for an orphan again with
   `index.md` added, as `skill://ctx-memory-ingest/references/thread-writes.md` says.

       {"records": [
         {"path": "decisions/new-item.md", "content": "<the whole new record>", "expect_sha256": "absent"},
         {"path": "projects/parent.md", "content": "<the whole page, now linking [[decisions/new-item]]>", "expect_sha256": "<its data.sha256>"}
       ]}

10. Report each window on a `window-result` line, as
    `skill://ctx-memory-ingest/references/dispositions.md` says, which gives every message
    `ctx_pending` listed of it a disposition, save those your prompt names as already having
    one. Write a window's line as soon as its records are written, every `ctx_record_put` and
    `ctx_record_rm` call for them having returned, in your next message, alone on its line, and
    go on to the next window: if the time limit stops the session later, the runner still keeps
    that window. A record counts from a line that is not your last only if you wrote it after
    your previous `window-result` line, so never write the line in the message that makes the
    write, and write a record again for the window that names it: writing back the text it holds
    now, with its `data.sha256`, changes nothing and counts. Otherwise name that record only on
    your last line. Write each line outside every source-text wrapper. End your last message
    with one `window-result` line, alone and last, that names every window you finished. You
    never move the marker: once the session has ended, the runner moves the marker past each
    window, or records the page, whose listed messages all have a disposition. Work a window
    with a `page` as large-windows.md says.


## When a cycle fails

The next cycle resumes after the marker: a window this one was partway through is read again,
and its records are updated, not minted twice. Its prompt names the messages of that window
that already have a disposition, from a `window-result` line this cycle wrote before it stopped,
and those need none again. A record an earlier cycle wrote that already holds a message counts
from a line that is not your last only once you write it again after your previous
`window-result` line, as step 10 says. Report a disposition only for a message whose records
you have written, or that needs none, never to get past a failure.
